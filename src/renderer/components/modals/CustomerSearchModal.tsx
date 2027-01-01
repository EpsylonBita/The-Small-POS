import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import { gsap } from 'gsap';
import { useGSAP } from '@gsap/react';
import React, { useState, useEffect, useCallback, useId, useRef } from 'react';
import {
  AlertTriangle,
  ArrowRight,
  Ban,
  BedDouble,
  BellRing,
  CalendarClock,
  Check,
  Edit,
  Mail,
  MapPin,
  Minus,
  Phone,
  Search,
  StickyNote,
  Trash2,
  User,
  UserRoundPlus,
  ChevronRight,
  X,
} from 'lucide-react';
import { DeliveryScooterIcon, PickupHandBagIcon } from '../icons/OrderTypeGlyphs';
import TableOrderIcon from '../icons/TableOrderIcon';
import { useTranslation } from 'react-i18next';
import toast from 'react-hot-toast';
import { posApiDelete, posApiGet } from '../../utils/api-helpers';
import './customer-windows.css';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import { ConfirmDialog } from '../ui/ConfirmDialog';
import { formatDate } from '../../utils/format';
import { storeLacksCustomers } from '../../services/store-acquisitions';
import { CustomerMessagingAction } from '../../features/customer-messaging/CustomerMessagingAction';
import { getResolvedTerminalCredentials } from '../../services/terminal-credentials';
import {
  resolveSelectedCustomerAddress,
  withMaterializedCustomerAddresses,
} from '../../utils/customer-addresses';
import { getBridge } from '../../../lib';
import { toValidLatLng } from '../../utils/coordinates';
import {
  customerAddressWriteErrorText,
  expectCustomerAddressWrite,
} from '../../utils/customer-address-write-refusal';
import type { CallerIdRequestedOrderType } from '../../services/caller-id-order-flow';

interface CustomerAddress {
  id: string;
  street_address: string;
  street?: string;
  city: string;
  postal_code?: string;
  floor_number?: string;
  notes?: string;
  coordinates?:
    | { lat: number; lng: number }
    | { type: 'Point'; coordinates: [number, number] };
  latitude?: number | null;
  longitude?: number | null;
  address_type: string;
  is_default: boolean;
  created_at: string;
  updated_at?: string;
  version?: number;
  is_legacy_fallback?: boolean;
}

interface Customer {
  id: string;
  phone: string;
  name: string;
  email?: string;
  address?: string;
  postal_code?: string;
  floor_number?: string;
  notes?: string;
  name_on_ringer?: string;
  coordinates?:
    | { lat: number; lng: number }
    | { type: 'Point'; coordinates: [number, number] };
  latitude?: number | null;
  longitude?: number | null;
  version?: number;
  addresses?: CustomerAddress[];
  /** The saved address the order goes to (and that a full edit edits). */
  selected_address_id?: string | null;
  is_banned?: boolean;
  ban_reason?: string;
  banned_at?: string;
}

interface CustomerSearchModalBaseProps {
  isOpen: boolean;
  onClose: () => void;
  /** Pre-selected customer to show directly (e.g., after editing an address) */
  initialCustomer?: Customer | null;
  /** Initial phone/name used by passive lookup flows such as incoming Caller ID. */
  initialSearchTerm?: string;
  /** Optional normalized API lookup key while the full number remains visible. */
  initialLookupTerm?: string;
  /** Forces a fresh lookup when a new event repeats the same search term. */
  searchRequestKey?: string;
  /** Fired after the visible modal has committed for this request. */
  onDisplayed?: () => void;
  /**
   * Turns passive Caller ID lookup into a large, single-screen workspace.
   * Search state stays mounted while the workspace is minimized.
   */
  callerIdWorkspace?: {
    minimized: boolean;
    enabledOrderTypes: CallerIdRequestedOrderType[];
    onMinimize: () => void;
    onOrderTypeSelected: (
      orderType: CallerIdRequestedOrderType,
      customer: Customer | null,
      visiblePhone: string,
    ) => void;
  };
}

gsap.registerPlugin(useGSAP);

/** How long a press on a Caller ID address card lasts before its actions show. */
const ADDRESS_LONG_PRESS_MS = 500;
const ADDRESS_ACTION_BUTTONS = '[data-address-actions-open] [data-address-action]';

/** Full motion, the reduced-motion fade, or none at all (no matchMedia, as in tests). */
function addressMotionMode(): 'full' | 'reduced' | 'none' {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return 'none';
  return window.matchMedia('(prefers-reduced-motion: reduce)').matches ? 'reduced' : 'full';
}

type CustomerSearchModalProps = CustomerSearchModalBaseProps & (
  | {
      lookupOnly: true;
      /** Safe Caller ID actions; customer mutation controls remain hidden. */
      onCustomerSelected?: (customer: Customer) => void;
      onAddNewCustomer?: (phone: string) => void;
      onContinueWithoutCustomer?: (phone: string) => void;
      onAddNewAddress?: (customer: Customer) => void;
      /**
       * Founder 22/11/2026: a long press on a saved address shows Edit and
       * Delete for that address. Customer edit and delete stay hidden.
       */
      onEditAddress?: (customer: Customer, addressId: string) => void;
      onEditCustomer?: never;
    }
  | {
      lookupOnly?: false;
      onCustomerSelected: (customer: Customer) => void;
      onAddNewCustomer: (phone: string) => void;
      onContinueWithoutCustomer?: never;
      onAddNewAddress?: (customer: Customer) => void;
      onEditAddress?: never;
      onEditCustomer?: (customer: Customer) => void;
    }
);

const resolveAddressStreet = (address?: Partial<CustomerAddress> | null): string => {
  if (!address) return '';

  const streetAddress = typeof address.street_address === 'string'
    ? address.street_address.trim()
    : '';
  if (streetAddress) return streetAddress;

  return typeof address.street === 'string' ? address.street.trim() : '';
};

export const normalizeCustomerAddress = (address: any): CustomerAddress => {
  const normalizedStreet = resolveAddressStreet(address);
  // Strict: an address without coordinates keeps none. Number(null) === 0
  // used to hand the address editor the point (0,0), which the zone check
  // then reported as "out of delivery area".
  const point = toValidLatLng(address?.coordinates, address?.latitude, address?.longitude);
  return {
    ...address,
    id: address?.id ?? '',
    city: typeof address?.city === 'string' ? address.city : '',
    street: normalizedStreet,
    street_address: normalizedStreet,
    postal_code: typeof address?.postal_code === 'string' ? address.postal_code : '',
    floor_number: typeof address?.floor_number === 'string' ? address.floor_number : '',
    name_on_ringer: typeof address?.name_on_ringer === 'string' ? address.name_on_ringer : '',
    notes: address?.notes ?? address?.delivery_notes ?? '',
    delivery_notes: address?.notes ?? address?.delivery_notes ?? '',
    coordinates: point ?? undefined,
    latitude: point?.lat ?? null,
    longitude: point?.lng ?? null,
    address_type: typeof address?.address_type === 'string' ? address.address_type : 'delivery',
    is_default: Boolean(address?.is_default),
    created_at: typeof address?.created_at === 'string' ? address.created_at : '',
    version: address?.version ?? 1,
  };
};

const normalizeCustomerAddresses = (addresses: any): CustomerAddress[] => {
  if (!Array.isArray(addresses)) return [];
  return addresses.map((address) => normalizeCustomerAddress(address));
};

/** Maps a customer from the POS API or the terminal's local cache. */
export const toCustomerRecord = (c: any): Customer =>
  withMaterializedCustomerAddresses({
    id: c.id,
    phone: c.phone,
    name: c.name,
    email: c.email,
    address: c.address,
    city: c.city,
    postal_code: c.postal_code,
    floor_number: c.floor_number,
    notes: c.notes,
    name_on_ringer: c.name_on_ringer,
    ...(() => {
      const point = toValidLatLng(c.coordinates, c.latitude, c.longitude);
      return {
        coordinates: point ?? undefined,
        latitude: point?.lat ?? null,
        longitude: point?.lng ?? null,
      };
    })(),
    version: c.version,
    addresses: normalizeCustomerAddresses(c.addresses),
    is_banned: c.is_banned,
    ban_reason: c.ban_reason,
    banned_at: c.banned_at,
  }) as Customer;

const PHONE_LIKE_QUERY = /^[0-9+\-\s()]+$/;

const ModalDisplayedReporter: React.FC<{
  requestKey?: string;
  onDisplayed?: () => void;
  displayedRequestRef: React.MutableRefObject<string | null>;
}> = ({ requestKey, onDisplayed, displayedRequestRef }) => {
  useEffect(() => {
    const displayKey = requestKey ?? 'default-open';
    if (displayedRequestRef.current === displayKey) return;
    displayedRequestRef.current = displayKey;
    onDisplayed?.();
  }, [displayedRequestRef, onDisplayed, requestKey]);

  return null;
};

export const CustomerSearchModal: React.FC<CustomerSearchModalProps> = ({
  isOpen,
  onClose,
  onCustomerSelected,
  onAddNewCustomer,
  onAddNewAddress,
  onEditAddress,
  onEditCustomer,
  initialCustomer,
  initialSearchTerm,
  initialLookupTerm,
  searchRequestKey,
  onDisplayed,
  onContinueWithoutCustomer,
  lookupOnly = false,
  callerIdWorkspace,
}) => {
  const bridge = getBridge();
  const { t } = useTranslation();
  // Presentation only: preserve every existing reveal condition (founder 11/11/2026).
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };
  const [searchQuery, setSearchQuery] = useState('');
  const [lookupQuery, setLookupQuery] = useState('');
  const [customer, setCustomer] = useState<Customer | null>(null);
  const [customers, setCustomers] = useState<Customer[]>([]);
  const [isSearching, setIsSearching] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Results came from the customers saved on this till: the server could not
  // be asked (offline customer search, 13/10/2026).
  const [showingSavedCustomers, setShowingSavedCustomers] = useState(false);
  const [searchTimeout, setSearchTimeout] = useState<ReturnType<typeof setTimeout> | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const searchInputId = useId();
  const searchDisposedRef = useRef(false);
  const searchRequestSeqRef = useRef(0);
  const suppressAutomaticLookupRef = useRef(Boolean(initialCustomer));
  const displayedRequestRef = useRef<string | null>(null);
  // Caller ID looks a number up in this terminal's customer cache first, so a
  // known customer appears without the number leaving the POS (and offline).
  const localFirstPhoneLookupRef = useRef(Boolean(callerIdWorkspace));
  localFirstPhoneLookupRef.current = Boolean(callerIdWorkspace);
  const [selectedAddressId, setSelectedAddressId] = useState<string | null>(null);
  // Caller ID: the address whose Edit and Delete a long press revealed
  // (founder 22/11/2026). GSAP draws the hold, the card's pop and the
  // buttons' entrance; without matchMedia (tests) nothing animates.
  const addressActionsByLongPress = lookupOnly && Boolean(onEditAddress);
  const [actionsAddressId, setActionsAddressId] = useState<string | null>(null);
  const addressListRef = useRef<HTMLDivElement | null>(null);
  const addressHoldRef = useRef<{ kill: () => void } | null>(null);
  const addressLongPressRef = useRef(false);
  const { contextSafe: addressMotionSafe } = useGSAP(() => {
    if (!actionsAddressId) return;
    const mode = addressMotionMode();
    const buttons = addressListRef.current?.querySelectorAll(ADDRESS_ACTION_BUTTONS);
    if (mode === 'none' || !buttons?.length) return;
    if (mode === 'reduced') {
      gsap.fromTo(buttons, { autoAlpha: 0 }, { autoAlpha: 1, duration: 0.12, clearProps: 'opacity,visibility' });
      return;
    }
    gsap.fromTo(
      buttons,
      { x: 12, scale: 0.85, autoAlpha: 0 },
      {
        x: 0, scale: 1, autoAlpha: 1, duration: 0.28, ease: 'back.out(1.6)', stagger: 0.06,
        clearProps: 'transform,opacity,visibility',
      },
    );
  }, { scope: addressListRef, dependencies: [actionsAddressId] });
  useEffect(() => () => addressHoldRef.current?.kill(), []);

  /** A press on a Caller ID address card: after the hold, its actions show. */
  const startAddressHold = addressMotionSafe((card: HTMLElement, addressId: string) => {
    const reveal = () => {
      addressHoldRef.current = null;
      addressLongPressRef.current = true;
      setActionsAddressId(addressId);
    };
    if (addressMotionMode() !== 'full') {
      const timer = window.setTimeout(reveal, ADDRESS_LONG_PRESS_MS);
      addressHoldRef.current = { kill: () => window.clearTimeout(timer) };
      return;
    }
    const bar = card.querySelector('[data-address-hold]');
    gsap.to(card, { scale: 0.98, duration: 0.1, ease: 'power2.out', overwrite: 'auto' });
    addressHoldRef.current = gsap.fromTo(bar, { scaleX: 0, autoAlpha: 1 }, {
      scaleX: 1,
      duration: ADDRESS_LONG_PRESS_MS / 1000,
      ease: 'none',
      onComplete: () => {
        // The card pops back as its actions arrive; the bar fades away.
        gsap.to(card, { scale: 1, duration: 0.24, ease: 'back.out(2.2)', clearProps: 'transform' });
        gsap.to(bar, { autoAlpha: 0, duration: 0.15, onComplete: () => { gsap.set(bar, { scaleX: 0, autoAlpha: 1 }); } });
        reveal();
      },
    });
  });

  /** The press ended before the hold did: rewind the bar and the card. */
  const cancelAddressHold = addressMotionSafe((card: HTMLElement | null) => {
    const pending = addressHoldRef.current;
    addressHoldRef.current = null;
    if (!pending) return;
    pending.kill();
    if (!card || addressMotionMode() !== 'full') return;
    gsap.to(card, { scale: 1, duration: 0.12, ease: 'power2.out', clearProps: 'transform' });
    gsap.to(card.querySelector('[data-address-hold]'), { scaleX: 0, duration: 0.15, ease: 'power2.out' });
  });

  /** Hide the revealed actions: the buttons leave quickly, last one first. */
  const closeAddressActions = addressMotionSafe(() => {
    const closing = actionsAddressId;
    if (!closing) return;
    const finish = () => setActionsAddressId((current) => (current === closing ? null : current));
    const mode = addressMotionMode();
    const buttons = addressListRef.current?.querySelectorAll(ADDRESS_ACTION_BUTTONS);
    if (mode === 'none' || !buttons?.length) {
      finish();
      return;
    }
    gsap.to(buttons, mode === 'full'
      ? { x: 8, scale: 0.9, autoAlpha: 0, duration: 0.14, ease: 'power2.in', stagger: { each: 0.03, from: 'end' }, onComplete: finish }
      : { autoAlpha: 0, duration: 0.1, onComplete: finish });
  });
  const [showDeleteConfirm, setShowDeleteConfirm] = useState(false);
  const [isDeleting, setIsDeleting] = useState(false);

  const resolvePosCredentials = useCallback(async (): Promise<{ posKey: string; termId: string }> => {
    const resolved = await getResolvedTerminalCredentials();
    const posKey = (resolved.apiKey || '').trim();
    const termId = (resolved.terminalId || '').trim();

    return { posKey, termId };
  }, []);

  const nextSearchRequestId = () => {
    searchRequestSeqRef.current += 1;
    return searchRequestSeqRef.current;
  };

  const isSearchRequestStale = (requestId: number) =>
    searchDisposedRef.current || requestId !== searchRequestSeqRef.current;

  // Initialize either a pre-selected customer or a passive lookup request.
  useEffect(() => {
    if (!isOpen) return;

    nextSearchRequestId();
    setCustomers([]);
    setError(null);
    setIsSearching(false);
    setActionsAddressId(null);

    if (initialCustomer) {
      suppressAutomaticLookupRef.current = true;
      const materializedCustomer = withMaterializedCustomerAddresses({
        ...initialCustomer,
        addresses: normalizeCustomerAddresses(initialCustomer.addresses),
      }) as Customer;
      setCustomer(materializedCustomer);
      setSelectedAddressId(resolveSelectedCustomerAddress(materializedCustomer)?.id ?? null);
      setSearchQuery(initialCustomer.phone || '');
      setLookupQuery(initialCustomer.phone || '');
      return;
    }

    suppressAutomaticLookupRef.current = false;
    setCustomer(null);
    setSearchQuery(initialSearchTerm?.trim() ?? '');
    setLookupQuery(initialLookupTerm?.trim() || initialSearchTerm?.trim() || '');
  }, [
    isOpen,
    initialCustomer,
    initialLookupTerm,
    initialSearchTerm,
    searchRequestKey,
  ]);

  // Auto-select default or first address when customer is found. The customer
  // object can be re-set after the operator already picked an address (the
  // lookup pipeline materializes/refreshes it), so a still-valid pick must
  // survive — resetting to the default here silently lost the operator's
  // choice (and made the caller-id address test flake on CI timing).
  useEffect(() => {
    if (customer) {
      setSelectedAddressId((current) => {
        if (current && customer.addresses?.some((addr) => addr.id === current)) {
          return current;
        }
        return resolveSelectedCustomerAddress(customer)?.id ?? null;
      });
    } else {
      setSelectedAddressId(null);
    }
  }, [customer]);


  // Debounced search function - now supports phone or name
  const searchCustomer = useCallback(async (query: string) => {
    if (!query.trim() || query.length < 3) {
      nextSearchRequestId();
      setCustomer(null);
      setCustomers([]);
      setError(null);
      setIsSearching(false);
      return;
    }

    const requestId = nextSearchRequestId();
    setIsSearching(true);
    setError(null);
    setCustomer(null);
    setCustomers([]);
    setShowingSavedCustomers(false);

    try {
      if (localFirstPhoneLookupRef.current && PHONE_LIKE_QUERY.test(query.trim())) {
        // A customer already stored on this terminal is resolved locally: no
        // request, so it also works offline. Only a local miss falls through
        // to the regular customer search below.
        try {
          const cached = await getBridge().customers.lookupByPhone(query.trim(), {
            cacheOnly: true,
          });
          if (isSearchRequestStale(requestId)) return;
          if (cached && typeof cached === 'object' && (cached as { id?: unknown }).id) {
            setError(null);
            setCustomer(toCustomerRecord(cached));
            setCustomers([]);
            return;
          }
        } catch {
          if (isSearchRequestStale(requestId)) return;
        }
      }

      // A store without the customers module asks the server nothing: only the
      // customers this till already holds can answer.
      if (storeLacksCustomers()) {
        const saved = await getBridge().customers.search(query.trim(), { cacheOnly: true });
        if (isSearchRequestStale(requestId)) return;
        const held = Array.isArray(saved) ? saved.map((c: any) => toCustomerRecord(c)) : [];
        if (held.length === 1) setCustomer(held[0]);
        else if (held.length > 1) setCustomers(held);
        else setError(t('modals.customerSearch.customerNotFound'));
        return;
      }

      const { posKey, termId } = await resolvePosCredentials();
      if (isSearchRequestStale(requestId)) return;

      // Check if we have credentials before making the request
      if (!posKey && !termId) {
        console.warn('[CustomerSearch] No POS credentials found. Please configure terminal in Settings.');
        setError(t('modals.customerSearch.configureTerminal'));
        setIsSearching(false);
        return;
      }

      // Use POS-authenticated endpoint with both search and phone parameters for compatibility
      // The search parameter supports phone or name; phone is for backward compatibility with older API versions
      const encodedQuery = encodeURIComponent(query.trim());
      const endpoint = `pos/customers?search=${encodedQuery}&phone=${encodedQuery}`;

      // Build headers with POS authentication
      const headers: Record<string, string> = { 'Content-Type': 'application/json' };
      if (posKey) {
        headers['x-pos-api-key'] = String(posKey);
      }
      if (termId) {
        headers['x-terminal-id'] = String(termId);
      }

      console.log('[CustomerSearch] Searching with credentials:', {
        hasApiKey: !!posKey,
        hasTerminalId: !!termId,
        endpoint
      });

      const result = await posApiGet<any>(endpoint, {
        headers,
        credentials: 'omit', // Don't send cookies for POS endpoint
      });

      if (isSearchRequestStale(requestId)) return;

      if (!result.success) {
        if (result.status === 401) {
          console.warn('[CustomerSearch] Authentication failed (401). Check terminal credentials in Settings.');
          setError(t('modals.customerSearch.authFailed'));
          setIsSearching(false);
          return;
        }
        throw new Error(result.error || `HTTP ${result.status || 'error'}`);
      }

      const payload = result.data;

      // Handle multiple results
      if (payload?.success && payload.multiple && payload.customers) {
        const customersList = payload.customers.map((c: any) => toCustomerRecord(c));
        setError(null);
        setCustomers(customersList);
        setCustomer(null);
      } else if (payload?.success && payload.customer) {
        // Single customer result
        const customerObj = toCustomerRecord(payload.customer);

        // Clear error when customer is found
        setError(null);
        setCustomer(customerObj);
        setCustomers([]);
      } else {
        if (query.length >= 3) {
          setError(t('modals.customerSearch.customerNotFound'));
        }
      }
    } catch (err) {
      if (isSearchRequestStale(requestId)) return;
      console.error('Error searching customer:', err);
      // The server could not be asked: search the customers this till holds
      // (looked up, created, synced from the directory, Caller ID) by name or
      // phone, without a request. It used to find only a query typed exactly
      // as one answered online.
      try {
        const saved = await getBridge().customers.search(query.trim(), { cacheOnly: true });
        if (isSearchRequestStale(requestId)) return;
        const savedCustomers = Array.isArray(saved) ? saved.map((c: any) => toCustomerRecord(c)) : [];
        if (savedCustomers.length > 0) {
          setShowingSavedCustomers(true);
          setError(null);
          if (savedCustomers.length === 1) {
            setCustomer(savedCustomers[0]);
            setCustomers([]);
          } else {
            setCustomers(savedCustomers);
            setCustomer(null);
          }
          return;
        }
      } catch {
        if (isSearchRequestStale(requestId)) return;
      }
      setError(t('modals.customerSearch.searchError'));
    } finally {
      if (!isSearchRequestStale(requestId)) {
        setIsSearching(false);
      }
    }
  }, [resolvePosCredentials, t]);

  // Real-time search effect
  useEffect(() => {
    if (suppressAutomaticLookupRef.current) return;

    // Clear any existing timeout
    if (searchTimeout) {
      clearTimeout(searchTimeout);
    }

    // Set a new timeout for debounced search
    const newTimeout = setTimeout(() => {
      searchCustomer(lookupQuery);
    }, 300); // 300ms delay

    setSearchTimeout(newTimeout);

    // Cleanup function
    return () => {
      if (newTimeout) {
        clearTimeout(newTimeout);
      }
    };
  }, [lookupQuery, searchCustomer, searchRequestKey]);

  // Manual search function (keeping for backward compatibility)
  const handleManualSearch = () => {
    suppressAutomaticLookupRef.current = false;
    if (searchTimeout) {
      clearTimeout(searchTimeout);
    }
    searchCustomer(lookupQuery);
  };

  const buildSelectedCustomer = (): Customer | null => {
    if (!customer) return null;

    let addressToUse = selectedAddressId;
    if (!addressToUse && customer.addresses && customer.addresses.length > 0) {
      addressToUse = resolveSelectedCustomerAddress(customer)?.id ?? null;
    }

    const selectedAddr = addressToUse
      ? customer.addresses?.find((address) => address.id === addressToUse)
      : undefined;
    if (!selectedAddr) return customer;

    return {
      ...customer,
      address: resolveAddressStreet(selectedAddr) || customer.address || '',
      city: selectedAddr.city,
      postal_code: selectedAddr.postal_code,
      floor_number: selectedAddr.floor_number,
      notes: selectedAddr.notes || customer.notes,
      coordinates: selectedAddr.coordinates ?? customer.coordinates,
      latitude: selectedAddr.latitude ?? customer.latitude ?? null,
      longitude: selectedAddr.longitude ?? customer.longitude ?? null,
      selected_address_id: selectedAddr.id,
    } as Customer;
  };

  const handleSelectCustomer = () => {
    const selectedCustomer = buildSelectedCustomer();
    if (selectedCustomer) onCustomerSelected?.(selectedCustomer);
  };

  const handleAddNewCustomer = () => {
    // Pass the search query - if it looks like a phone number, use it as phone
    const isLikelyPhone = /^[0-9+\-\s()]+$/.test(searchQuery.trim());
    onAddNewCustomer?.(isLikelyPhone ? searchQuery : '');
    // Don't close here - let the parent handle the flow
    // onClose();
  };

  const handleAddNewAddress = () => {
    if (customer && onAddNewAddress) {
      onAddNewAddress(customer);
    }
  };

  const handleEditCustomer = () => {
    if (customer && onEditCustomer) {
      // Founder decision 5 (29/09/2026): the full "Edit customer" form edits
      // the address the cashier picked here, not the default one, so it is
      // handed on as the selected address (AddCustomerModal edit mode
      // prefills and writes that address).
      onEditCustomer({
        ...customer,
        selected_address_id: selectedAddressId ?? customer.selected_address_id,
      });
    }
  };

  // Show delete confirmation dialog
  const handleDeleteCustomer = () => {
    if (!customer) return;
    setShowDeleteConfirm(true);
  };

  // Perform actual deletion after confirmation
  const performDeleteCustomer = async () => {
    if (!customer) return;

    setIsDeleting(true);
    try {
      const result = await posApiDelete<any>(`pos/customers/${customer.id}`);

      if (result.success && result.data?.success !== false) {
        // Clear the customer from state
        setCustomer(null);
        setCustomers([]);
        setSearchQuery('');
        setShowDeleteConfirm(false);
        // Show styled success toast
        toast.success(t('modals.customerSearch.deleteSuccess'));
      } else {
        throw new Error(result.error || 'Failed to delete customer');
      }
    } catch (err) {
      console.error('Error deleting customer:', err);
      // Show styled error toast
      toast.error(t('modals.customerSearch.deleteFailed'));
    } finally {
      setIsDeleting(false);
    }
  };

  const handleKeyPress = (e: React.KeyboardEvent) => {
    if (e.key === 'Enter') {
      handleManualSearch();
    }
  };

  const handleSearchChange = (e: React.ChangeEvent<HTMLInputElement>) => {
    suppressAutomaticLookupRef.current = false;
    const value = e.target.value;
    setSearchQuery(value);
    setLookupQuery(value);

    // Clear previous results immediately when typing
    if (value.length < searchQuery.length) { // User is deleting
      setCustomer(null);
      setCustomers([]);
      setError(null);
    }
  };

  // Reset state when modal closes; mark disposed to cancel in-flight searches
  useEffect(() => {
    if (isOpen) {
      searchDisposedRef.current = false;
    } else {
      searchDisposedRef.current = true;
      searchRequestSeqRef.current += 1;
      setSearchQuery('');
      setLookupQuery('');
      setCustomer(null);
      setCustomers([]);
      setError(null);
      setIsSearching(false);
      if (searchTimeout) {
        clearTimeout(searchTimeout);
        setSearchTimeout(null);
      }
    }
  }, [isOpen, searchTimeout]);

  // Keep the search field focused when the modal opens so keyboard input can start immediately.
  useEffect(() => {
    if (isOpen) {
      const timer = setTimeout(() => {
        const el = searchInputRef.current;
        if (el) {
          el.focus();
          el.select();
        }
      }, 120);
      return () => clearTimeout(timer);
    }
  }, [isOpen]);

  // Helper to select a customer from the list - fetch fresh data with addresses
  const handleSelectFromList = async (selectedCustomer: Customer) => {
    const requestId = nextSearchRequestId();
    if (storeLacksCustomers()) {
      setCustomer(selectedCustomer);
      setCustomers([]);
      return;
    }
    setIsSearching(true);
    try {
      // Fetch fresh customer data with addresses using the customer's phone
      const { posKey, termId } = await resolvePosCredentials();
      if (isSearchRequestStale(requestId)) return;

      // Fetch by exact phone to get full customer data with addresses
      const endpoint = `pos/customers?phone=${encodeURIComponent(selectedCustomer.phone)}`;
      const headers: Record<string, string> = { 'Content-Type': 'application/json' };
      if (posKey) headers['x-pos-api-key'] = String(posKey);
      if (termId) headers['x-terminal-id'] = String(termId);

      const result = await posApiGet<any>(endpoint, { headers, credentials: 'omit' });
      if (isSearchRequestStale(requestId)) return;
      const payload = result.success ? result.data : null;

      if (result.success && payload?.success && payload.customer) {
          console.log('[CustomerSearch] Full customer data received:', {
            id: payload.customer.id,
            name: payload.customer.name,
            name_on_ringer: payload.customer.name_on_ringer,
            addressCount: payload.customer.addresses?.length,
            addresses: payload.customer.addresses?.map((a: any) => ({
              id: a.id,
              street: resolveAddressStreet(a),
              notes: a.notes
            }))
          });
          const customerObj = {
            id: payload.customer.id,
            phone: payload.customer.phone,
            name: payload.customer.name,
            email: payload.customer.email,
            address: payload.customer.address,
            postal_code: payload.customer.postal_code,
            floor_number: payload.customer.floor_number,
            notes: payload.customer.notes,
            name_on_ringer: payload.customer.name_on_ringer,
            version: payload.customer.version,
            addresses: normalizeCustomerAddresses(payload.customer.addresses),
            is_banned: payload.customer.is_banned,
            ban_reason: payload.customer.ban_reason,
            banned_at: payload.customer.banned_at,
          };
          setCustomer(customerObj);
          setCustomers([]);
          return;
      }
      // Fallback to using the selected customer from list if fetch fails
      setCustomer(selectedCustomer);
      setCustomers([]);
    } catch (err) {
      if (isSearchRequestStale(requestId)) return;
      console.error('Error fetching customer details:', err);
      // Fallback to using the selected customer from list
      setCustomer(selectedCustomer);
      setCustomers([]);
    } finally {
      if (!isSearchRequestStale(requestId)) {
        setIsSearching(false);
      }
    }
  };

  if (isOpen && callerIdWorkspace?.minimized) return null;

  const customerMissing = error === t('modals.customerSearch.customerNotFound');
  const showAddCustomer = !callerIdWorkspace && Boolean(onAddNewCustomer) && lookupQuery.length >= 3
    && !isSearching && ((!lookupOnly && Boolean(customer)) || customerMissing);

  return (
    <LiquidGlassModal
      isOpen={isOpen}
      onClose={onClose}
      title={t('modals.customerSearch.title')}
      header={callerIdWorkspace ? (
        <div className="liquid-glass-modal-header pos-glass-header--plain">
          <h2 className="liquid-glass-modal-title">
            {t('modals.customerSearch.title')}
          </h2>
          <div className="ml-4 flex items-center gap-2">
            <button
              type="button"
              onClick={callerIdWorkspace.onMinimize}
              className="liquid-glass-modal-close"
              aria-label={t('app.window.minimize', 'Minimize')}
            >
              <Minus className="h-5 w-5" />
            </button>
            <button
              type="button"
              onClick={onClose}
              className="liquid-glass-modal-close"
              aria-label={t('common.actions.close', 'Close')}
            >
              <X className="h-5 w-5" />
            </button>
          </div>
        </div>
      ) : undefined}
      ariaLabel={callerIdWorkspace ? t('modals.customerSearch.title') : undefined}
      size={callerIdWorkspace ? 'xl' : 'sm'}
      className={callerIdWorkspace ? 'max-w-6xl! max-h-[90vh]! pos-progressive-form [&_.liquid-glass-modal-header]:border-b-0!' : 'customer-window customer-search-window pos-progressive-form'}
      contentClassName={callerIdWorkspace ? 'px-6! pb-6!' : 'customer-window-scroll'}
      closeOnBackdrop={true}
      closeOnEscape={true}
      initialFocusRef={searchInputRef}
    >
      <ModalDisplayedReporter
        requestKey={searchRequestKey}
        onDisplayed={onDisplayed}
        displayedRequestRef={displayedRequestRef}
      />

      {/* Search Input */}
      <div className={callerIdWorkspace ? 'pos-glass-form-card mb-3' : 'customer-search-field'}>
        <label
          htmlFor={searchInputId}
          className="block text-xs font-semibold mb-1.5 liquid-glass-modal-text-muted"
        >
          {t('modals.customerSearch.searchLabel', 'Phone Number or Name')}
        </label>
        <div className="relative">
          <Search className="absolute left-3 top-1/2 z-10 h-5 w-5 -translate-y-1/2 text-(--pos-s-muted)" aria-hidden="true" />
          <input
            id={searchInputId}
            ref={searchInputRef}
            type="text"
            value={searchQuery}
            onChange={handleSearchChange}
            onKeyDown={handleKeyPress}
            placeholder={t('modals.customerSearch.searchPlaceholder', 'Enter phone or name...')}
            className="customer-search-yellow-input liquid-glass-modal-input pos-glass-field min-h-touch w-full rounded-xl px-3 py-3 pl-10 transition-all focus:outline-hidden"
            autoFocus
          />
          {/* Real-time search indicator */}
          {isSearching && (
            <div className="absolute right-3 top-1/2 transform -translate-y-1/2">
              <div className="w-4 h-4 border-2 border-(--pos-s-border) border-t-yellow-500 rounded-full animate-spin"></div>
            </div>
          )}
        </div>
        {searchQuery.length > 0 && searchQuery.length < 3 && (
          <p className="text-xs liquid-glass-modal-text-muted mt-1">
            {t('modals.customerSearch.searchingHint')}
          </p>
        )}
      </div>

      {showingSavedCustomers && !isSearching && (
        <p
          className="mb-3 text-xs font-medium text-(--pos-s-warn)"
          data-testid="customer-search-saved-results"
        >
          {t('modals.customerSearch.offlineSavedResults')}
        </p>
      )}

      {/* Error Message */}
      <AnimatePresence initial={false}>
        {error && !(customerMissing && (callerIdWorkspace || showAddCustomer)) && (
        <motion.div {...revealMotion} key="reveal-1" role="alert" className="pos-glass-form-card mb-3 p-3! text-red-800 dark:text-red-400 text-sm">
          {error}
        </motion.div>
        )}
      </AnimatePresence>

      <AnimatePresence initial={false}>

        {callerIdWorkspace &&
        !isSearching &&
        error === t('modals.customerSearch.customerNotFound') && (
        <motion.div {...revealMotion} key="reveal-2" className="mb-5 flex flex-wrap items-center justify-between gap-3">
          <p className="font-medium text-red-600 dark:text-red-400">
            {t('modals.customerSearch.customerNotFound')}
          </p>
          <button
            type="button"
            onClick={handleAddNewCustomer}
            className="pos-solid-btn pos-solid-btn--md pos-solid-btn--primary pos-raised--tint [--pos-tint:var(--pos-s-yellow)]"
          >
            <User className="h-5 w-5" aria-hidden="true" />
            {t('modals.customerSearch.addNewCustomer')}
          </button>
        </motion.div>
        )}
      </AnimatePresence>

      {/* Multiple Customers Found */}
      <AnimatePresence initial={false}>
        {customers.length > 0 && !customer && (
        <motion.div {...revealMotion} key="reveal-3" className="mb-4">
          <p className="text-sm liquid-glass-modal-text-muted mb-2">
            {t('modals.customerSearch.multipleResults', { count: customers.length })}
          </p>
          <div className="customer-search-matches max-h-60 overflow-y-auto space-y-3 pr-1 scrollbar-hide">
            {customers.map((c) => (
              <button
                type="button"
                key={c.id}
                className={`pos-glass-tap-card relative min-h-touch w-full cursor-pointer p-4 text-left`}
                onClick={() => handleSelectFromList(c)}
              >
                <div className="flex items-center gap-3">
                  <User className={`h-6 w-6 shrink-0 ${c.is_banned ? 'text-(--pos-s-bad)' : 'text-(--pos-s-muted)'}`} aria-hidden="true" />
                  <div className="flex-1 min-w-0">
                    <div className="flex items-center gap-2">
                      <p className={`font-medium truncate ${c.is_banned ? 'text-(--pos-s-bad)' : 'text-(--pos-s-fg)'}`}>{c.name}</p>
                      {c.is_banned && (
                        <span className="flex items-center gap-1 text-xs font-semibold text-(--pos-s-bad)">
                          <Ban className="w-3 h-3" />
                          {t('modals.customerSearch.banned', 'BANNED')}
                        </span>
                      )}
                    </div>
                    <p className="mt-1 flex items-center gap-1.5 text-sm text-(--pos-s-muted)">
                      <Phone className="h-4 w-4 shrink-0" aria-hidden="true" />
                      <span>{c.phone}</span>
                    </p>
                    {c.is_banned && c.ban_reason && (
                      <p className="mt-1 flex items-center gap-1 text-xs text-(--pos-s-bad)">
                        <AlertTriangle className="h-3 w-3" aria-hidden="true" />
                        {c.ban_reason}
                      </p>
                    )}
                  </div>
                  {!callerIdWorkspace && <ChevronRight className="h-5 w-5 shrink-0" aria-hidden="true" />}
                </div>
              </button>
            ))}
          </div>
        </motion.div>
        )}
      </AnimatePresence>

      <AnimatePresence initial={false}>

        {customer && (
        <motion.div {...revealMotion} key="reveal-4" className={`pos-glass-form-card mb-3`} data-testid="customer-search-customer">
          {/* Banned Customer Warning Banner */}
          <AnimatePresence initial={false}>
            {customer.is_banned && (
            <motion.div {...revealMotion} key="reveal-5" className="pos-glass-form-card mb-3 p-3!">
              <div className="flex items-center gap-2 text-red-500 mb-1">
                <Ban className="w-5 h-5" />
                <span className="font-semibold text-sm uppercase tracking-wide">
                  {t('modals.customerSearch.bannedCustomer', 'Banned Customer')}
                </span>
              </div>
              {customer.ban_reason && (
                <p className="text-sm text-red-400 flex items-start gap-2 mt-2">
                  <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
                  <span>{t('modals.customerSearch.banReason', 'Reason')}: {customer.ban_reason}</span>
                </p>
              )}
              {customer.banned_at && (
                <p className="text-xs text-red-400 mt-1 ml-6">
                  {t('modals.customerSearch.bannedOn', 'Banned on')}: {formatDate(customer.banned_at)}
                </p>
              )}
            </motion.div>
            )}
          </AnimatePresence>

          <div className="flex items-center gap-3">
            <User className={`h-7 w-7 shrink-0 ${customer.is_banned ? 'text-(--pos-s-bad)' : 'text-(--pos-s-muted)'}`} aria-hidden="true" />
            <div className="flex min-w-0 flex-1 flex-col items-start gap-1">
              <div className="flex min-w-0 items-center gap-2">
                <h3 className={`max-w-full truncate text-lg font-semibold ${customer.is_banned ? 'text-(--pos-s-bad)' : 'text-(--pos-s-fg)'}`}>
                  {customer.name}
                </h3>
                {customer.is_banned && (
                  <span className="flex items-center gap-1 text-xs font-semibold text-(--pos-s-bad)">
                    <Ban className="w-3 h-3" />
                    {t('modals.customerSearch.banned', 'BANNED')}
                  </span>
                )}
              </div>
              <p className="flex items-center gap-1.5 text-sm text-(--pos-s-muted)">
                <Phone className="h-4 w-4 shrink-0" aria-hidden="true" />
                <span>{customer.phone}</span>
              </p>
            </div>
          </div>
          {isOpen && customer.id && (
            <CustomerMessagingAction key={customer.id} customerId={customer.id} />
          )}

          {customer.addresses && customer.addresses.length > 0 ? (
            // Multiple addresses - show a card for EACH address
            <div ref={addressListRef} className={callerIdWorkspace
              ? 'mt-4 grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3'
              : 'mt-3 space-y-2'}>
              <p
                className={`mb-1 text-xs font-semibold uppercase tracking-wider text-(--pos-s-muted) ${callerIdWorkspace ? 'md:col-span-2 xl:col-span-3' : ''}`}
              >
                {t('modals.customerSearch.addresses', 'Addresses')}
              </p>
              {addressActionsByLongPress && (
                <p
                  className={`-mt-1 mb-1 text-xs text-(--pos-s-muted) ${callerIdWorkspace ? 'md:col-span-2 xl:col-span-3' : ''}`}
                >
                  {t('modals.customerSearch.addressActionsHint', 'Press and hold an address to edit or delete it.')}
                </p>
              )}
              {customer.addresses.map((addr) => {
                const isSelected = selectedAddressId === addr.id;
                const actionsOpen = addressActionsByLongPress && actionsAddressId === addr.id;
                const requestDeleteAddress = () => {
                  // Use toast confirmation for address deletion
                  toast((toastInstance) => (
                    <div className="flex flex-col gap-3">
                      <p className="text-sm font-medium">{t('modals.customerSearch.confirmDeleteAddress', 'Delete this address?')}</p>
                      <div className="flex gap-2">
                        <button
                          onClick={async () => {
                            toast.dismiss(toastInstance.id);
                            try {
                              // A refusal (the address or customer is gone at the
                              // office, this register's own refusals) is named and
                              // the address stays listed; its `error` is a machine
                              // code and is never shown.
                              const result = expectCustomerAddressWrite(
                                t,
                                await bridge.customers.deleteAddress(customer.id, addr.id),
                                'delete',
                                'modals.customerSearch.deleteAddressFailed',
                              );
                              setCustomer(prev => prev ? {
                                ...prev,
                                addresses: prev.addresses?.filter(a => a.id !== addr.id)
                              } : null);
                              setActionsAddressId(prev => (prev === addr.id ? null : prev));
                              if (isSelected) {
                                const remaining = customer.addresses?.filter(a => a.id !== addr.id);
                                setSelectedAddressId(remaining?.[0]?.id || null);
                              }
                              toast.success(
                                result.queued
                                  ? t('modals.customerSearch.deleteAddressQueued', 'Address deleted and queued for sync')
                                  : t('modals.customerSearch.deleteAddressSuccess', 'Address deleted'),
                              );
                            } catch (err) {
                              console.error('Error deleting address:', err);
                              toast.error(customerAddressWriteErrorText(t, err, 'modals.customerSearch.deleteAddressFailed'));
                            }
                          }}
                          className="pos-solid-btn pos-solid-btn--sm pos-solid-btn--danger"
                        >
                          {t('common.delete', 'Delete')}
                        </button>
                        <button
                          onClick={() => toast.dismiss(toastInstance.id)}
                          className="pos-solid-btn pos-solid-btn--sm"
                        >
                          {t('common.cancel', 'Cancel')}
                        </button>
                      </div>
                    </div>
                  ), { duration: 10000 });
                };
                return (
                  <div
                    key={addr.id}
                    role="button"
                    tabIndex={0}
                    aria-pressed={isSelected}
                    aria-keyshortcuts={addressActionsByLongPress ? 'Shift+F10' : undefined}
                    onClick={() => {
                      // The release that ends a long press is not a tap: it
                      // keeps the current selection and the revealed actions.
                      if (addressLongPressRef.current) {
                        addressLongPressRef.current = false;
                        return;
                      }
                      if (actionsAddressId && actionsAddressId !== addr.id) closeAddressActions();
                      setSelectedAddressId(addr.id);
                    }}
                    onPointerDown={addressActionsByLongPress ? (event) => {
                      addressLongPressRef.current = false;
                      cancelAddressHold(null);
                      // A secondary button opens the actions through contextmenu instead.
                      if (event.button > 0) return;
                      if ((event.target as HTMLElement).closest('button')) return;
                      startAddressHold(event.currentTarget, addr.id);
                    } : undefined}
                    onPointerUp={addressActionsByLongPress ? (event) => cancelAddressHold(event.currentTarget) : undefined}
                    onPointerLeave={addressActionsByLongPress ? (event) => cancelAddressHold(event.currentTarget) : undefined}
                    onPointerCancel={addressActionsByLongPress ? (event) => cancelAddressHold(event.currentTarget) : undefined}
                    onContextMenu={addressActionsByLongPress ? (event) => {
                      // A touch hold (and a right click) also raises the
                      // browser menu: it opens this address's actions instead.
                      event.preventDefault();
                      cancelAddressHold(event.currentTarget);
                      setActionsAddressId(addr.id);
                    } : undefined}
                    onKeyDown={(event) => {
                      // Keys on the card's own buttons (Edit, Delete) are theirs:
                      // Enter or Space must press that button, not select the address.
                      if (event.target !== event.currentTarget) return;
                      if (
                        addressActionsByLongPress
                        && (event.key === 'ContextMenu' || (event.shiftKey && event.key === 'F10'))
                      ) {
                        event.preventDefault();
                        setActionsAddressId(addr.id);
                        return;
                      }
                      if (event.key !== 'Enter' && event.key !== ' ') return;
                      event.preventDefault();
                      setSelectedAddressId(addr.id);
                    }}
                    data-address-selected={isSelected ? 'true' : undefined}
                    data-address-actions={actionsOpen ? 'true' : undefined}
                    className={`pos-glass-tap-card min-h-touch w-full cursor-pointer p-3 text-left focus-visible:outline-2 focus-visible:outline-yellow-400 ${isSelected
                      ? 'bg-(--pos-s-sel-bg)! text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)! [&_*]:text-(--pos-s-sel-fg)!'
                      : ''
                      } ${addressActionsByLongPress ? 'relative overflow-hidden touch-manipulation select-none [-webkit-touch-callout:none]' : ''}`}
                  >
                    <div className="flex items-start gap-2">
                      {/* Checkmark or MapPin icon */}
                      {isSelected ? (
                        <span className="mt-0.5 flex h-5 w-5 shrink-0 items-center justify-center rounded-full bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg)">
                          <Check className="h-3.5 w-3.5" strokeWidth={3} aria-hidden="true" />
                        </span>
                      ) : (
                        <MapPin className="mt-0.5 h-5 w-5 shrink-0 text-(--pos-s-muted)" aria-hidden="true" />
                      )}
                      <div className="flex-1 min-w-0">
                        <p className="text-sm font-semibold text-(--pos-s-fg)">
                          {resolveAddressStreet(addr)}
                        </p>
                        <p className="text-xs text-(--pos-s-muted)">
                          {[addr.city, addr.postal_code].filter(Boolean).join(', ')}
                        </p>
                        {addr.floor_number && (
                          <p className="text-xs text-(--pos-s-muted)">
                            {t('modals.customerSearch.floor')}: {addr.floor_number}
                          </p>
                        )}
                      </div>
                      {/* Operational actions are intentionally hidden for passive Caller ID lookup. */}
                      <AnimatePresence initial={false}>
                        {!lookupOnly && (
                      <motion.div {...revealMotion} key="reveal-6" className="flex items-center gap-1">
                        <button
                          onClick={(e) => {
                            e.stopPropagation();
                            if (onEditCustomer) {
                              onEditCustomer({ ...customer, editAddressId: addr.id } as any);
                            }
                          }}
                          className="pos-glass-field inline-flex min-h-touch min-w-touch items-center justify-center p-2"
                          aria-label={t('common.edit', 'Edit')}
                        >
                          <Edit className="h-4 w-4" aria-hidden="true" />
                        </button>
                        <button
                          onClick={async (e) => {
                            e.stopPropagation();
                            requestDeleteAddress();
                          }}
                          className="pos-solid-btn pos-solid-btn--danger min-h-touch min-w-touch p-2"
                          aria-label={t('common.delete', 'Delete')}
                        >
                          <Trash2 className="h-4 w-4" aria-hidden="true" />
                        </button>
                      </motion.div>
                        )}
                      </AnimatePresence>
                      {/* Caller ID: a long press on the address shows its own Edit and Delete
                          (founder 22/11/2026). Neutral raised faces; Delete's rose is the glow
                          behind it, and both keep their colours on the yellow selected card. */}
                      {actionsOpen && (
                        <div data-address-actions-open="true" className="flex shrink-0 items-center gap-2 self-center">
                          <button
                            type="button"
                            data-address-action="edit"
                            onClick={(e) => {
                              e.stopPropagation();
                              setActionsAddressId(null);
                              onEditAddress?.(customer, addr.id);
                            }}
                            className="pos-solid-btn min-h-touch min-w-touch p-2 [[data-address-selected=true]_&]:text-(--pos-s-fg)!"
                            aria-label={t('common.edit', 'Edit')}
                          >
                            <Edit className="h-[18px] w-[18px] [[data-address-selected=true]_&]:text-(--pos-s-fg)!" aria-hidden="true" />
                          </button>
                          <button
                            type="button"
                            data-address-action="delete"
                            onClick={(e) => {
                              e.stopPropagation();
                              requestDeleteAddress();
                            }}
                            className="pos-solid-btn pos-solid-btn--danger pos-raised--tint [--pos-tint:var(--pos-s-bad)] min-h-touch min-w-touch p-2 [[data-address-selected=true]_&]:text-(--pos-s-bad)!"
                            aria-label={t('common.delete', 'Delete')}
                          >
                            <Trash2 className="h-[18px] w-[18px] [[data-address-selected=true]_&]:text-(--pos-s-bad)!" aria-hidden="true" />
                          </button>
                        </div>
                      )}
                    </div>
                    {addressActionsByLongPress && (
                      <span
                        aria-hidden="true"
                        data-address-hold=""
                        className={`pointer-events-none absolute inset-x-3 bottom-1.5 h-[3px] rounded-full ${isSelected ? 'bg-(--pos-s-sel-fg)' : 'bg-(--pos-s-yellow)'}`}
                        style={{ transform: 'scaleX(0)', transformOrigin: 'left center' }}
                      />
                    )}
                  </div>
                );
              })}
            </div>
          ) : (
            // Single or no addresses - show full details as originally
            <div className="mt-3 space-y-1">
              {customer.email && (
                <p className="text-sm liquid-glass-modal-text-muted flex items-center gap-2">
                  <Mail className="w-4 h-4" aria-hidden="true" />
                  <span>{customer.email}</span>
                </p>
              )}
              {customer.address && (
                <p className="text-sm liquid-glass-modal-text-muted flex items-start gap-1">
                  <MapPin className="w-4 h-4 mt-0.5 shrink-0" />
                  <span>
                    {customer.address}
                    {customer.postal_code && ` (${customer.postal_code})`}
                    {customer.floor_number && `, ${t('modals.customerSearch.floor')}: ${customer.floor_number}`}
                  </span>
                </p>
              )}
              {customer.name_on_ringer && (
                <p className="flex items-center gap-2 text-sm text-(--pos-s-muted)">
                  <BellRing className="h-4 w-4 shrink-0" aria-hidden="true" />
                  <span>{t('modals.customerSearch.nameOnRinger')}: {customer.name_on_ringer}</span>
                </p>
              )}
              {customer.notes && (
                <p className="flex items-start gap-2 text-sm text-(--pos-s-muted)">
                  <StickyNote className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
                  <span>{customer.notes}</span>
                </p>
              )}
            </div>
          )}

          {!callerIdWorkspace && (!lookupOnly || Boolean(onCustomerSelected)) && (
            <>
              {/* Continue Button - prominent, shows selected address */}
              <button
                onClick={handleSelectCustomer}
                className="pos-solid-btn pos-solid-btn--md pos-solid-btn--primary pos-raised--tint [--pos-tint:var(--pos-s-yellow)] pos-solid-btn--wrap mt-4 w-full gap-2"
              >
                <span>
                  {selectedAddressId && customer.addresses?.find(a => a.id === selectedAddressId)
                    ? t('modals.customerSearch.continueWithAddress', 'Continue with {{address}}', {
                      address: resolveAddressStreet(customer.addresses.find(a => a.id === selectedAddressId))
                    })
                    : t('modals.customerSearch.continue', 'Continue')
                  }
                </span>
                <ArrowRight className="h-5 w-5 shrink-0" aria-hidden="true" />
              </button>

              {!lookupOnly && (
                <>
                  {/* Action Buttons - Add Address, Edit Customer, Delete */}
                  <div className="mt-3 grid grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto] gap-2">
            {/* Add Address Button */}
            {onAddNewAddress && (
              <button
                onClick={handleAddNewAddress}
                className="pos-solid-btn pos-solid-btn--sm pos-solid-btn--wrap min-w-0 gap-1.5"
              >
                <MapPin className="w-4 h-4 shrink-0" />
                {t('modals.customerSearch.addNewAddress')}
              </button>
            )}
            {/* Edit Customer Button */}
            {onEditCustomer && (
              <button
                onClick={handleEditCustomer}
                className="pos-solid-btn pos-solid-btn--sm pos-solid-btn--wrap min-w-0 gap-1.5"
              >
                <Edit className="w-4 h-4 shrink-0" />
                {t('modals.customerSearch.editCustomer')}
              </button>
            )}
            {/* Delete Customer Button */}
            <button
              onClick={handleDeleteCustomer}
              className="pos-solid-btn pos-solid-btn--sm pos-solid-btn--danger"
              aria-label={t('modals.customerSearch.deleteCustomer')}
            >
              <Trash2 className="w-4 h-4" />
            </button>
                  </div>
                </>
              )}
            </>
          )}
          {callerIdWorkspace && lookupOnly && onAddNewAddress && (
            <>
              {/* Caller ID add-address action */}
              <button
                type="button"
                onClick={handleAddNewAddress}
                className="pos-solid-btn pos-solid-btn--md mt-4 min-h-touch w-full gap-2"
              >
                <MapPin className="h-5 w-5" aria-hidden="true" />
                {t('modals.customerSearch.addNewAddress', 'Add address')}
              </button>
            </>
          )}
        </motion.div>
        )}
      </AnimatePresence>

      {!callerIdWorkspace && onContinueWithoutCustomer && lookupQuery.length >= 3 && !isSearching && error === t('modals.customerSearch.customerNotFound') && (
        <button
          type="button"
          onClick={() => onContinueWithoutCustomer(searchQuery.trim())}
          className="pos-solid-btn pos-solid-btn--md pos-solid-btn--primary pos-raised--tint [--pos-tint:var(--pos-s-yellow)] mb-3 w-full"
        >
          {t('modals.customerSearch.chooseOrderType', 'Continue to order type')}
        </button>
      )}

      <AnimatePresence initial={false}>

        {callerIdWorkspace &&
        !isSearching &&
        (Boolean(customer) || error === t('modals.customerSearch.customerNotFound')) && (
        <motion.section {...revealMotion} key="reveal-7"
          className="mb-4"
          aria-labelledby="caller-id-order-actions-title"
        >
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
            <div>
              <h3
                id="caller-id-order-actions-title"
                className="font-semibold liquid-glass-modal-text"
              >
                {t('orderFlow.selectOrderType', 'Select order type')}
              </h3>
              <p className="text-sm liquid-glass-modal-text-muted">
                {customer
                  ? t('modals.customerSearch.chooseAddressThenOrder', 'Choose an address for delivery, then continue directly.')
                  : t('modals.customerSearch.pickupWithoutCustomer', 'Pickup can continue without registering a customer. Delivery requires customer details.')}
              </p>
            </div>
          </div>
          <div className="grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-5">
            {callerIdWorkspace.enabledOrderTypes.map((type) => {
              const config = {
                delivery: {
                  label: t('orderFlow.deliveryOrder', 'Delivery'),
                  icon: <DeliveryScooterIcon className="h-full w-full" />,
                  tint: '[--pos-tint:#facc15]',
                  colour: 'text-yellow-800 dark:text-yellow-400',
                },
                pickup: {
                  label: t('orderFlow.pickupOrder', 'Pickup'),
                  icon: <PickupHandBagIcon className="h-full w-full" />,
                  tint: '[--pos-tint:#10b981]',
                  colour: 'text-emerald-800 dark:text-emerald-400',
                },
                'dine-in': {
                  label: t('orderFlow.tableOrder', 'Table'),
                  icon: <TableOrderIcon className="h-full w-full" strokeWidth={1.6} opticalScale={1.62} />,
                  tint: '[--pos-tint:#3b82f6]',
                  colour: 'text-[#1d4ed8] dark:text-[#60a5fa]',
                },
                room: {
                  label: t('orderFlow.roomOrder', 'Room'),
                  icon: <BedDouble className="h-full w-full" strokeWidth={1.5} />,
                  tint: '[--pos-tint:#a855f7]',
                  colour: 'text-[#7e22ce] dark:text-[#c084fc]',
                },
                service: {
                  label: t('orderFlow.serviceOrder', 'Service'),
                  icon: <CalendarClock className="h-full w-full" strokeWidth={1.5} />,
                  tint: '[--pos-tint:#06b6d4]',
                  colour: 'text-[#155e75] dark:text-[#22d3ee]',
                },
              }[type];
              return (
                <button
                  key={type}
                  type="button"
                  data-caller-id-order-type={type}
                  onClick={() => callerIdWorkspace.onOrderTypeSelected(
                    type,
                    buildSelectedCustomer(),
                    searchQuery.trim(),
                  )}
                  className={`pos-glass-tap-card flex min-h-[104px] flex-col items-center justify-center gap-2 px-4 py-4 font-bold liquid-glass-modal-text`}
                >
                  <span className="flex h-10 w-10 items-center justify-center" aria-hidden="true">{config.icon}</span>
                  <span className="text-center text-sm leading-tight">{config.label}</span>
                </button>
              );
            })}
          </div>
        </motion.section>
        )}
      </AnimatePresence>

      {/* Add New Customer Option - only after an authoritative not-found result in Caller ID mode. */}
      <AnimatePresence initial={false}>
        {showAddCustomer && (
        <motion.div {...revealMotion} key="reveal-8" className="pos-glass-form-card">
          <p role="status" className="mb-3 text-sm text-(--pos-s-muted)">
            {customer
              ? t('modals.customerSearch.differentPersonPrompt')
              : t('modals.customerSearch.notFoundPrompt')
            }
          </p>
          <button
            type="button"
            onClick={handleAddNewCustomer}
            className={`pos-solid-btn pos-solid-btn--md w-full gap-2 ${customer ? '' : `pos-solid-btn--primary pos-raised--tint [--pos-tint:var(--pos-s-yellow)]`}`}
          >
            <UserRoundPlus className="h-5 w-5" aria-hidden="true" />
            {t('modals.customerSearch.addNewCustomer')}
          </button>
        </motion.div>
        )}
      </AnimatePresence>

      {/* Delete Confirmation Dialog */}
      {!lookupOnly && (
        <ConfirmDialog
          isOpen={showDeleteConfirm}
          onClose={() => setShowDeleteConfirm(false)}
          onConfirm={performDeleteCustomer}
          title={t('modals.customerSearch.deleteCustomerTitle', 'Delete Customer')}
          message={t('modals.customerSearch.confirmDelete')}
          variant="error"
          confirmText={t('common.delete', 'Delete')}
          cancelText={t('common.cancel', 'Cancel')}
          isLoading={isDeleting}
        />
      )}
    </LiquidGlassModal>
  );
};
