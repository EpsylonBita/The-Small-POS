import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import React, { useEffect, useId, useRef, useState } from 'react';
import { AlertTriangle, Check, CheckCircle, Clock, MapPin } from 'lucide-react';
import toast from 'react-hot-toast';
import { useTranslation } from 'react-i18next';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import {
  buildAddressFingerprint,
  createAddressSessionToken,
  ensureAddressOfflineRuntime,
  extractStreetNumber,
  getSuggestionStreetLabel,
  formatAddressDistance,
  locateTypedAddress,
  resolveLocalEditDestination,
  resolveAddressSuggestion,
  searchAddressSuggestions,
  upsertVerifiedLocalCandidate,
  validateAddressForDelivery,
  type AddressSuggestion,
  type DeliveryValidationResult,
  type ValidationStatus,
} from '../../services/address-workflow';
import { streetNamesDiffer } from '../../services/address-street-name';
import { getResolvedTerminalCredentials } from '../../services/terminal-credentials';
import { MODULE_IDS, useAcquiredModules } from '../../hooks/useAcquiredModules';
import { parseSpecialAddressInput } from '../../utils/specialAddress';
import { toValidLatLng } from '../../utils/coordinates';
import { hasCustomerEditChanges, isSameCustomerEditDestination, mergedCustomerDestination } from '../../utils/orderCustomerEdit';

export interface EditCustomerInfoFormData {
  targets?: EditCustomerInfoFormData[];
  locations?: Map<EditCustomerInfoFormData, Partial<EditCustomerInfoFormData>>;
  mixed?: string[];
  name: string;
  phone: string;
  address: string;
  city?: string;
  /** Computed against the editor's original destination, not caller input. */
  destinationChanged?: boolean;
  postal_code?: string;
  delivery_floor?: string;
  name_on_ringer?: string;
  notes?: string;
  coordinates?: { lat: number; lng: number } | null;
  latitude?: number | null;
  longitude?: number | null;
  addressFingerprint?: string | null;
  customerId?: string | null;
  addressId?: string | null;
  orderType?: string;
  expectedVersion?: number;
  expectedLocalVersion?: number;
  placeId?: string;
  resolvedStreetNumber?: string;
  validationSource?: 'online' | 'offline_cache';
}

interface EditCustomerInfoModalProps {
  isOpen: boolean;
  orderCount: number;
  initialCustomerInfo: EditCustomerInfoFormData;
  onSave: (customerInfo: EditCustomerInfoFormData) => Promise<void> | void;
  onClose: () => void;
}

interface AddressSelectionDetails {
  city?: string;
  postalCode?: string;
  coordinates?: { lat: number; lng: number };
  placeId?: string;
  resolvedStreetNumber?: string;
  addressFingerprint?: string;
  validationSource?: 'online' | 'offline_cache';
  fromSuggestion?: boolean;
}

const editCustomerInputClass =
  'liquid-glass-modal-input pos-glass-field min-h-touch w-full px-4 py-2.5 pos-service-field';

export const EditCustomerInfoModal: React.FC<EditCustomerInfoModalProps> = ({
  isOpen,
  orderCount,
  initialCustomerInfo,
  onSave,
  onClose,
}) => {
  const { t, i18n } = useTranslation();
  const fieldId = useId();
  // Presentation only: preserve every existing reveal condition (founder 11/11/2026).
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };
  const { hasModule } = useAcquiredModules();
  const hasDeliveryModule = hasModule(MODULE_IDS.DELIVERY);
  const hasDeliveryZonesModule = hasModule(MODULE_IDS.DELIVERY_ZONES);
  const hasDeliveryPro = hasDeliveryModule && hasDeliveryZonesModule;
  const mixed = (field: string) => initialCustomerInfo.mixed?.includes(field);
  const [customerInfo, setCustomerInfo] = useState<EditCustomerInfoFormData>(initialCustomerInfo);
  const [isSaving, setIsSaving] = useState(false);
  const [isLoadingAddresses, setIsLoadingAddresses] = useState(false);
  const [addressSuggestions, setAddressSuggestions] = useState<AddressSuggestion[]>([]);
  const [selectedAddressDetails, setSelectedAddressDetails] = useState<AddressSelectionDetails | null>(null);
  const [addressCoordinates, setAddressCoordinates] = useState<{ lat: number; lng: number } | null>(null);
  const [validationResult, setValidationResult] = useState<DeliveryValidationResult | null>(null);
  const [validationStatus, setValidationStatus] = useState<ValidationStatus | 'idle'>('idle');
  const [validationSnapshot, setValidationSnapshot] = useState<string | null>(null);
  const [isValidatingDelivery, setIsValidatingDelivery] = useState(false);
  const [overrideApplied, setOverrideApplied] = useState(false);
  const [overrideReason, setOverrideReason] = useState('');
  const [providerPostalCode, setProviderPostalCode] = useState<string | null>(null);
  const [mapStreetName, setMapStreetName] = useState<string | null>(null);
  const typedLocateTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const cancelPendingAddressWork = () => {
    searchRequestRef.current += 1;
    if (typedLocateTimerRef.current) clearTimeout(typedLocateTimerRef.current);
    if (searchDebounceRef.current) clearTimeout(searchDebounceRef.current);
    setIsValidatingDelivery(false);
    setIsLoadingAddresses(false);
    setAddressSuggestions([]);
    setProviderPostalCode(null);
    setMapStreetName(null);
  };
  const searchDebounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const searchRequestRef = useRef(0);
  const sessionTokenRef = useRef<string | null>(null);
  const editGenerationRef = useRef(0);
  const destinationGenerationRef = useRef(0);
  const savingRef = useRef<number | null>(null);

  useEffect(() => {
    editGenerationRef.current += 1;
    destinationGenerationRef.current += 1;
    searchRequestRef.current += 1;
    if (!isOpen) {
      return;
    }

    setCustomerInfo(initialCustomerInfo);
    setAddressSuggestions([]);
    setSelectedAddressDetails(null);
    // Strict: an order without a real delivery point opens without one.
    const initialCoordinates = toValidLatLng(
      initialCustomerInfo.coordinates,
      initialCustomerInfo.latitude,
      initialCustomerInfo.longitude,
    );
    setAddressCoordinates(initialCoordinates);
    savingRef.current = null;
    setIsSaving(false);
    setValidationResult(null);
    setValidationStatus('idle');
    setValidationSnapshot(null);
    setIsValidatingDelivery(false);
    setOverrideApplied(false);
    setOverrideReason('');
    if (searchDebounceRef.current) {
      clearTimeout(searchDebounceRef.current);
      searchDebounceRef.current = null;
    }
    searchRequestRef.current += 1;
    sessionTokenRef.current = null;
  }, [isOpen, initialCustomerInfo]);

  useEffect(() => {
    cancelPendingAddressWork();
    destinationGenerationRef.current += 1;
    return () => {
      destinationGenerationRef.current += 1;
      if (typedLocateTimerRef.current) clearTimeout(typedLocateTimerRef.current);
    };
  }, [isOpen, initialCustomerInfo, hasDeliveryPro]);

  const clearValidation = (addressValue: string) => {
    const parsedAddress = parseSpecialAddressInput(addressValue);
    setSelectedAddressDetails(null);
    setAddressCoordinates(null);
    setValidationResult(null);
    setValidationSnapshot(null);
    setOverrideApplied(false);
    setOverrideReason('');
    setIsValidatingDelivery(false);

    if (!addressValue.trim()) {
      setValidationStatus('idle');
      return;
    }

    if (!hasDeliveryPro || initialCustomerInfo.targets || parsedAddress.shouldSkipZoneValidation) {
      setValidationStatus('idle');
      return;
    }

    setValidationStatus('requires_selection');
    setValidationResult({
      success: true,
      isValid: false,
      deliveryAvailable: false,
      validation_status: 'requires_selection',
      requires_override: false,
      house_number_match: true,
      message: t('modals.addCustomer.selectAddressForValidation', 'Select a real address from suggestions to validate delivery.'),
    });
  };

  const runValidation = async (
    address: string,
    details?: AddressSelectionDetails | null
  ): Promise<DeliveryValidationResult | null> => {
    const generation = destinationGenerationRef.current;
    const trimmedAddress = address.trim();
    if (!trimmedAddress) {
      return null;
    }

    if (parseSpecialAddressInput(trimmedAddress).shouldSkipZoneValidation) {
      const result: DeliveryValidationResult = {
        success: true,
        isValid: true,
        deliveryAvailable: true,
        validation_status: 'module_disabled',
        requires_override: false,
        house_number_match: true,
        message: t('modals.addCustomer.specialAddressModeTitle', 'Special address label detected'),
        address_fingerprint: buildAddressFingerprint(trimmedAddress),
      };
      setValidationResult(result);
      setValidationStatus('idle');
      setAddressCoordinates(null);
      setValidationSnapshot(result.address_fingerprint || buildAddressFingerprint(trimmedAddress));
      return result;
    }

    if (!hasDeliveryPro) {
      setValidationStatus('idle');
      return null;
    }

    const creds = await getResolvedTerminalCredentials();
    if (generation !== destinationGenerationRef.current) return null;
    const coords = details?.coordinates || addressCoordinates || undefined;
    const fallbackFingerprint = buildAddressFingerprint(trimmedAddress, coords);

    setIsValidatingDelivery(true);
    try {
      const result = await validateAddressForDelivery(trimmedAddress, {
        branchId: creds.branchId || undefined,
        orderAmount: 0,
        placeId: details?.placeId,
        coordinates: coords,
        inputStreetNumber: extractStreetNumber(trimmedAddress),
        resolvedStreetNumber: details?.resolvedStreetNumber,
        addressFingerprint: details?.addressFingerprint || fallbackFingerprint,
        validationSource: details?.validationSource,
      });

      if (generation !== destinationGenerationRef.current) return null;

      setValidationResult(result);
      setValidationStatus(result.validation_status);
      setValidationSnapshot(result.address_fingerprint || fallbackFingerprint);
      if (result.coordinates) {
        setAddressCoordinates(result.coordinates);
      } else if (coords) {
        setAddressCoordinates(coords);
      }
      if (result.validation_status === 'in_zone') {
        setOverrideApplied(false);
        setOverrideReason('');
      }

      return result;
    } catch (error) {
      if (generation !== destinationGenerationRef.current) return null;
      console.error('[EditCustomerInfoModal] validation error:', error);
      const fallback: DeliveryValidationResult = {
        success: false,
        isValid: false,
        deliveryAvailable: false,
        validation_status: 'unverified_offline',
        requires_override: true,
        house_number_match: true,
        message: t('modals.addCustomer.validationError'),
      };
      setValidationResult(fallback);
      setValidationStatus('unverified_offline');
      return fallback;
    } finally {
      if (generation === destinationGenerationRef.current) setIsValidatingDelivery(false);
    }
  };

  const ensureValidationForSubmit = async (): Promise<DeliveryValidationResult | null> => {
    const address = customerInfo.address.trim();
    if (!address) {
      return null;
    }

    if (!hasDeliveryPro) {
      return null;
    }

    const coords = selectedAddressDetails?.coordinates || addressCoordinates || undefined;
    const currentFingerprint = buildAddressFingerprint(address, coords);

    if (validationResult && validationSnapshot === currentFingerprint) {
      return validationResult;
    }

    return runValidation(address, selectedAddressDetails);
  };

  const evaluateValidationDecision = (result: DeliveryValidationResult | null): string | null => {
    if (!hasDeliveryPro) {
      return null;
    }

    if (!result) {
      return t('modals.addCustomer.selectAddressForValidation', 'Select a real address from suggestions to validate delivery.');
    }

    if (result.validation_status === 'in_zone' || result.validation_status === 'module_disabled') {
      return null;
    }

    if (result.validation_status === 'requires_selection') {
      return t('modals.addCustomer.selectAddressForValidation', 'Select a real address from suggestions to validate delivery.');
    }

    if (result.validation_status === 'out_of_zone' || result.validation_status === 'unverified_offline') {
      if (!overrideApplied) {
        return t('modals.addCustomer.outOfZoneOverrideRequired', 'Accept override and provide a reason to continue.');
      }
      if (overrideReason.trim().length < 6) {
        return t('modals.addCustomer.overrideReasonRequired', 'Override reason must be at least 6 characters.');
      }
      return null;
    }

    return t('modals.addCustomer.validationError');
  };

  const searchAddresses = async (input: string, requestId: number) => {
    if (!hasDeliveryPro) {
      setAddressSuggestions([]);
      setIsLoadingAddresses(false);
      return;
    }

    try {
      const creds = await getResolvedTerminalCredentials();
      await ensureAddressOfflineRuntime(creds.branchId || undefined);
      const results = await searchAddressSuggestions(input, {
        branchId: creds.branchId || undefined,
        limit: 5,
        sessionToken: sessionTokenRef.current || undefined,
      });
      if (requestId !== searchRequestRef.current) {
        return;
      }
      setAddressSuggestions(results);
    } catch (error) {
      if (requestId !== searchRequestRef.current) {
        return;
      }
      console.error('Error searching addresses:', error);
      setAddressSuggestions([]);
      toast.error(t('modals.editCustomer.addressSuggestionsFailed'));
    } finally {
      if (requestId === searchRequestRef.current) {
        setIsLoadingAddresses(false);
      }
    }
  };

  const scheduleAddressSearch = (input: string) => {
    if (searchDebounceRef.current) {
      clearTimeout(searchDebounceRef.current);
      searchDebounceRef.current = null;
    }

    if (!hasDeliveryPro) {
      searchRequestRef.current += 1;
      sessionTokenRef.current = null;
      setIsLoadingAddresses(false);
      setAddressSuggestions([]);
      return;
    }

    if (input.length < 3) {
      searchRequestRef.current += 1;
      sessionTokenRef.current = null;
      setIsLoadingAddresses(false);
      setAddressSuggestions([]);
      return;
    }

    const requestId = ++searchRequestRef.current;
    if (!sessionTokenRef.current) {
      sessionTokenRef.current = createAddressSessionToken();
    }
    setIsLoadingAddresses(true);
    searchDebounceRef.current = setTimeout(() => {
      void searchAddresses(input, requestId);
    }, 200);
  };

  const handleAddressSuggestionClick = async (suggestion: AddressSuggestion) => {
    editGenerationRef.current += 1;
    const generation = ++destinationGenerationRef.current;
    cancelPendingAddressWork();
    const sessionToken = sessionTokenRef.current;
    sessionTokenRef.current = null;
    try {
      const creds = await getResolvedTerminalCredentials();
      if (generation !== destinationGenerationRef.current) return;
      const resolved = await resolveAddressSuggestion(suggestion, customerInfo.address, {
        branchId: creds.branchId || undefined,
        sessionToken: sessionToken || undefined,
      });
      if (generation !== destinationGenerationRef.current) return;

      void upsertVerifiedLocalCandidate({
        place_id: resolved.placeId || suggestion.place_id,
        branch_id: creds.branchId || undefined,
        name: resolved.streetAddress,
        formatted_address: resolved.formattedAddress || suggestion.formatted_address || resolved.streetAddress,
        city: resolved.city || undefined,
        postal_code: resolved.postalCode || undefined,
        location: resolved.coordinates || suggestion.location || undefined,
        resolved_street_number: resolved.resolvedStreetNumber || undefined,
        address_fingerprint: resolved.addressFingerprint,
        source: resolved.validationSource,
        verified: true,
      });

      const details: AddressSelectionDetails = {
        city: resolved.city || undefined,
        postalCode: resolved.postalCode || undefined,
        coordinates: resolved.coordinates,
        placeId: resolved.placeId || suggestion.place_id,
        resolvedStreetNumber: resolved.resolvedStreetNumber,
        addressFingerprint: resolved.addressFingerprint,
        validationSource: resolved.validationSource,
        fromSuggestion: true,
      };

      setCustomerInfo((prev) => ({
        ...prev,
        address: resolved.streetAddress,
        city: resolved.city || prev.city,
        postal_code: resolved.postalCode || prev.postal_code,
      }));
      setSelectedAddressDetails(details);
      setMapStreetName(streetNamesDiffer(resolved.streetAddress, resolved.route) ? resolved.route! : null);
      setAddressCoordinates(details.coordinates || null);
      setAddressSuggestions([]);
      sessionTokenRef.current = null;

      await runValidation(resolved.streetAddress, details);
      if (generation !== destinationGenerationRef.current) return;
      toast.success(t('modals.editCustomer.addressAndPostalUpdated'));
    } catch (error) {
      if (generation !== destinationGenerationRef.current) return;
      console.error('Error getting place details:', error);
      const fallback =
        getSuggestionStreetLabel(suggestion) ||
        String(suggestion?.formatted_address || '').split(',')[0] ||
        String(suggestion?.formatted_address || '');

      setCustomerInfo((prev) => ({
        ...prev,
        address: fallback,
      }));
      setAddressSuggestions([]);
      sessionTokenRef.current = null;
      clearValidation(fallback);
      toast.success(t('modals.editCustomer.addressUpdated'));
    }
  };

  const handleSave = async () => {
    if (savingRef.current !== null) return;
    const requiresValue = (key: 'name' | 'phone' | 'delivery_floor' | 'name_on_ringer') =>
      !initialCustomerInfo.mixed || (customerInfo[key] || '').trim() !== (initialCustomerInfo[key] || '').trim();
    if (requiresValue('name') && !customerInfo.name.trim()) {
      toast.error(t('modals.editCustomer.nameRequired'));
      return;
    }

    if (requiresValue('phone') && !customerInfo.phone.trim()) {
      toast.error(t('modals.editCustomer.phoneRequired'));
      return;
    }

    // «Υπηρεσίες» (`service`) is a counter sale like a pickup: no delivery floor.
    const delivery = customerInfo.orderType !== 'pickup' && customerInfo.orderType !== 'dine-in' && customerInfo.orderType !== 'service';
    if (delivery && requiresValue('delivery_floor') && !customerInfo.delivery_floor?.trim()) {
      toast.error(t('modals.editCustomer.floorRequired'));
      return;
    }

    if (delivery && requiresValue('name_on_ringer') && !customerInfo.name_on_ringer?.trim()) {
      toast.error(t('modals.editCustomer.nameOnRingerRequired'));
      return;
    }

    const generation = editGenerationRef.current;
    const sameDestination = isSameCustomerEditDestination(customerInfo, initialCustomerInfo) && !selectedAddressDetails;
    savingRef.current = generation;
    setIsSaving(true);
    try {
      const targets = initialCustomerInfo.targets;
      const locations: EditCustomerInfoFormData['locations'] = new Map();
      if (targets && !sameDestination) {
        const creds = await getResolvedTerminalCredentials();
        for (const row of targets) {
          const destination = mergedCustomerDestination(customerInfo, row, initialCustomerInfo);
          if (isSameCustomerEditDestination(destination, row) || parseSpecialAddressInput(destination.address).shouldSkipZoneValidation) continue;
          const needsZone = hasDeliveryPro && row.orderType === 'delivery';
          const result = await resolveLocalEditDestination(destination, creds.branchId || undefined, needsZone);
          if (generation !== editGenerationRef.current) return;
          if (needsZone && (!result || !result.success || !['in_zone', 'module_disabled'].includes(result.validation_status))) {
            toast.error(t('modals.editCustomer.checkSeparately', 'An address could not be verified. Edit that order separately.'));
            return;
          }
          if (result) locations.set(row, { coordinates: result.coordinates, addressFingerprint: result.address_fingerprint });
        }
      }
      const validation = delivery && !sameDestination && !targets ? await ensureValidationForSubmit() : null;
      if (generation !== editGenerationRef.current) return;
      const decisionError = delivery && !sameDestination && !targets ? evaluateValidationDecision(validation) : null;
      if (decisionError) { toast.error(decisionError); return; }
      const isSpecialAddress = parseSpecialAddressInput(customerInfo.address).shouldSkipZoneValidation;
      const savedCoordinates = isSpecialAddress
        ? null
        : sameDestination ? toValidLatLng(initialCustomerInfo.coordinates, initialCustomerInfo.latitude, initialCustomerInfo.longitude)
          : toValidLatLng(validation?.coordinates || addressCoordinates || selectedAddressDetails?.coordinates);
      await onSave({
        expectedVersion: customerInfo.expectedVersion,
        expectedLocalVersion: customerInfo.expectedLocalVersion,
        ...(targets ? { locations } : {}),
        destinationChanged: !sameDestination,
        orderType: customerInfo.orderType, customerId: customerInfo.customerId,
        addressId: sameDestination ? initialCustomerInfo.addressId : null,
        name: customerInfo.name.trim(),
        phone: customerInfo.phone.trim(),
        address: customerInfo.address.trim(),
        city: customerInfo.city,
        postal_code: customerInfo.postal_code?.trim() || undefined,
        ...(!sameDestination ? {
          placeId: selectedAddressDetails?.placeId,
          resolvedStreetNumber: selectedAddressDetails?.resolvedStreetNumber,
          validationSource: selectedAddressDetails?.validationSource,
        } : {}),
        delivery_floor: customerInfo.delivery_floor?.trim() || undefined,
        name_on_ringer: customerInfo.name_on_ringer?.trim() || undefined,
        notes: customerInfo.notes?.trim() || undefined,
        coordinates: savedCoordinates,
        latitude: savedCoordinates?.lat ?? null,
        longitude: savedCoordinates?.lng ?? null,
        addressFingerprint:
          sameDestination ? initialCustomerInfo.addressFingerprint ?? null
            : selectedAddressDetails?.addressFingerprint || validation?.address_fingerprint || validationSnapshot || null,
      });
    } catch (error) {
      if (generation === editGenerationRef.current) toast.error(t('modals.editCustomer.saveFailed'));
    } finally {
      if (savingRef.current === generation) {
        savingRef.current = null;
        setIsSaving(false);
      }
    }
  };

  const handleClose = () => {
    editGenerationRef.current += 1;
    destinationGenerationRef.current += 1;
    searchRequestRef.current += 1;
    setCustomerInfo(initialCustomerInfo);
    setAddressSuggestions([]);
    setSelectedAddressDetails(null);
    setAddressCoordinates(null);
    setValidationResult(null);
    setValidationStatus('idle');
    setValidationSnapshot(null);
    setOverrideApplied(false);
    setOverrideReason('');
    cancelPendingAddressWork();
    onClose();
  };

  const scheduleTypedLocation = (fields: { street: string; city?: string; postalCode?: string }) => {
    if (!isOpen || !hasDeliveryPro || !navigator.onLine || !extractStreetNumber(fields.street)
      || parseSpecialAddressInput(fields.street).shouldSkipZoneValidation) return;
    const generation = destinationGenerationRef.current;
    typedLocateTimerRef.current = setTimeout(async () => {
      if (generation !== destinationGenerationRef.current || !navigator.onLine) return;
      setIsValidatingDelivery(true);
      try {
        const creds = await getResolvedTerminalCredentials();
        if (generation !== destinationGenerationRef.current) return;
        const result = await locateTypedAddress(fields, { branchId: creds.branchId || undefined });
        if (generation !== destinationGenerationRef.current || !navigator.onLine || !result.located) return;
        setSelectedAddressDetails({ ...result.details, city: fields.city, postalCode: fields.postalCode });
        setAddressCoordinates(result.details.coordinates || null);
        setProviderPostalCode(result.postalCodeDiffers ? result.providerPostalCode || null : null);
        setMapStreetName(streetNamesDiffer(fields.street, result.details.route) ? result.details.route! : null);
        await runValidation(fields.street, result.details);
      } catch {
        // Keep requires_selection when the provider or an old server cannot locate it.
      } finally {
        if (generation === destinationGenerationRef.current) setIsValidatingDelivery(false);
      }
    }, 700);
  };

  const handleInputChange = (field: keyof EditCustomerInfoFormData, value: string) => {
    editGenerationRef.current += 1;
    setCustomerInfo((prev) => ({
      ...prev,
      [field]: value,
    }));

    if (field === 'address') {
      cancelPendingAddressWork();
      destinationGenerationRef.current += 1;
      scheduleAddressSearch(value);
      clearValidation(value);
    } else if (field === 'postal_code' || field === 'city') {
      destinationGenerationRef.current += 1;
      cancelPendingAddressWork();
      clearValidation(customerInfo.address);
      if (!initialCustomerInfo.targets) scheduleTypedLocation({ street: customerInfo.address, city: field === 'city' ? value : customerInfo.city,
        postalCode: field === 'postal_code' ? value : customerInfo.postal_code });
    }
  };

  useEffect(() => {
    return () => {
      if (searchDebounceRef.current) {
        clearTimeout(searchDebounceRef.current);
      }
      searchRequestRef.current += 1;
      editGenerationRef.current += 1;
      destinationGenerationRef.current += 1;
      sessionTokenRef.current = null;
    };
  }, []);

  return (
    <LiquidGlassModal
      isOpen={isOpen}
      onClose={handleClose}
      title={t('modals.editCustomer.title')}
      size="xl"
      className="max-w-3xl! pos-progressive-form pos-service-window customer-edit-window"
      footer={(
        /* Fixed action bar: rendered below the scroll body so Save/Cancel stay visible without scrolling. */
        <div className="pos-service-footer">
          <button
            type="button"
            onClick={handleClose}
            className="pos-service-action"
          >
            {t('modals.editCustomer.cancel')}
          </button>
          <button
            type="button"
            onClick={handleSave}
            disabled={isSaving || isValidatingDelivery || (orderCount > 1 && !selectedAddressDetails &&
              !hasCustomerEditChanges(customerInfo, initialCustomerInfo))}
            className="pos-service-action pos-service-primary"
          >
            <Check size={18} aria-hidden="true" />
            {isSaving ? t('modals.editCustomer.saving') : t('modals.editCustomer.saveChanges')}
          </button>
        </div>
      )}
    >
      <p className="text-sm liquid-glass-modal-text-muted mb-3">
        {t('modals.editCustomer.updateMessage', { count: orderCount })}
      </p>

      <div className="space-y-3 shrink-0">
        <div className="pos-service-group grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div>
            <label htmlFor={`${fieldId}-name`} className="block text-sm font-semibold mb-1.5">
              {t('modals.editCustomer.customerName')}
            </label>
            <input
              type="text"
              id={`${fieldId}-name`}
              value={customerInfo.name}
              onChange={(e) => handleInputChange('name', e.target.value)}
              placeholder={mixed('name') ? t('modals.editCustomer.mixed', 'Different values') : t('modals.editCustomer.customerNamePlaceholder')}
              className={editCustomerInputClass}
            />
          </div>

          <div>
            <label htmlFor={`${fieldId}-phone`} className="block text-sm font-semibold mb-1.5">
              {t('modals.editCustomer.phoneNumber')}
            </label>
            <input
              type="tel"
              id={`${fieldId}-phone`}
              value={customerInfo.phone}
              onChange={(e) => handleInputChange('phone', e.target.value)}
              placeholder={mixed('phone') ? t('modals.editCustomer.mixed', 'Different values') : t('modals.editCustomer.phoneNumberPlaceholder')}
              className={editCustomerInputClass}
            />
          </div>
        </div>
        <div className="pos-service-group space-y-3">
          <div className="customer-edit-address">
            <div className="relative min-w-0">
              <label htmlFor={`${fieldId}-address`} className="block text-sm font-semibold mb-1.5">
                {t('modals.editCustomer.address')}
              </label>
              <div className="relative">
                <MapPin className="absolute left-3 top-1/2 transform -translate-y-1/2 w-5 h-5 liquid-glass-modal-field-icon" />
                <input
                  type="text"
                  id={`${fieldId}-address`}
                  value={customerInfo.address}
                  onChange={(e) => handleInputChange('address', e.target.value)}
                  placeholder={
                    mixed('address') ? t('modals.editCustomer.mixed', 'Different values') : hasDeliveryPro
                      ? t('modals.addCustomer.streetPlaceholder')
                      : t('modals.editCustomer.manualAddressPlaceholder')
                  }
                  className={`${editCustomerInputClass} customer-edit-street`}
                />
                {hasDeliveryPro && isLoadingAddresses && (
                  <div className="absolute right-3 top-1/2 transform -translate-y-1/2">
                    <div className="w-4 h-4 border-2 border-(--pos-s-border) border-t-amber-500 rounded-full animate-spin"></div>
                  </div>
                )}
              </div>

              {!hasDeliveryPro && (
                <p className="mt-2 text-xs liquid-glass-modal-text-muted">
                  {t('modals.editCustomer.manualAddressEntryHint')}
                </p>
              )}

              {hasDeliveryPro && addressSuggestions.length > 0 && (
                <div className="absolute z-9999 w-full mt-1 pos-glass-form-card customer-edit-suggestions p-2! space-y-2 shadow-lg max-h-48 overflow-y-auto scrollbar-hide">
                  {addressSuggestions.map((suggestion, index) => (
                    <button
                      key={suggestion.place_id || index}
                      onClick={() => handleAddressSuggestionClick(suggestion)}
                      className="pos-glass-tap-card min-h-touch w-full px-4 py-3 text-left focus-visible:outline-2 focus-visible:outline-yellow-400"
                    >
                      <div className="flex items-start gap-2">
                        <MapPin className="w-4 h-4 text-gray-400 mt-1 shrink-0" />
                        <div>
                          <p className="text-sm font-medium liquid-glass-modal-text">
                            {getSuggestionStreetLabel(suggestion)}
                          </p>
                          <p className="text-xs liquid-glass-modal-text-muted">
                            {suggestion.secondary_text || suggestion.formatted_address}
                            {formatAddressDistance(suggestion.distance_meters, i18n?.resolvedLanguage || i18n?.language) && ` · ${formatAddressDistance(suggestion.distance_meters, i18n?.resolvedLanguage || i18n?.language)}`}
                          </p>
                        </div>
                      </div>
                    </button>
                  ))}
                </div>
              )}
            </div>

            <div>
              <label htmlFor={`${fieldId}-postal_code`} className="block text-sm font-semibold mb-1.5">
                {t('modals.editCustomer.postalCode')}
                {customerInfo.postal_code && (
                  <span className="text-green-600 dark:text-green-400 text-xs ml-2">{t('modals.editCustomer.autoFilled')}</span>
                )}
              </label>
              <input
                type="text"
                id={`${fieldId}-postal_code`}
                value={customerInfo.postal_code || ''}
                onChange={(e) => handleInputChange('postal_code', e.target.value)}
                placeholder={mixed('postal_code') ? t('modals.editCustomer.mixed', 'Different values') : t('modals.editCustomer.postalCodePlaceholder')}
                className={editCustomerInputClass}
              />
              {providerPostalCode && <p className="mt-1 text-xs liquid-glass-modal-text-muted">{t('modals.addCustomer.mapPostalCodeDiffers', { code: providerPostalCode })}</p>}
            </div>
          </div>

          {initialCustomerInfo.mixed && (
            <div>
              <label htmlFor={`${fieldId}-city`} className="block text-sm font-semibold mb-1.5">
                {t('modals.addCustomer.cityLabel')}
              </label>
              <input id={`${fieldId}-city`} value={customerInfo.city || ''}
                onChange={e => handleInputChange('city', e.target.value)}
                placeholder={mixed('city') ? t('modals.editCustomer.mixed', 'Different values') : t('modals.addCustomer.cityPlaceholder')}
                className={editCustomerInputClass} />
            </div>
          )}

          {mapStreetName && <p className="mt-1 text-xs liquid-glass-modal-text-muted">{t('modals.addCustomer.mapStreetNameDiffers', { street: mapStreetName })}</p>}

          <AnimatePresence initial={false}>

            {hasDeliveryPro && validationResult && (
            <motion.div {...revealMotion} key="reveal-1" className="pos-glass-form-card space-y-3">
              <div className="text-sm font-medium liquid-glass-modal-text flex items-center gap-2">
                <MapPin className="w-4 h-4" />
                {t('modals.addCustomer.deliveryValidation')}
              </div>

              {isValidatingDelivery && (
                <div className="flex items-center gap-2 text-amber-500 text-sm">
                  <Clock className="w-4 h-4 animate-spin" />
                  {t('modals.addCustomer.validatingAddress')}
                </div>
              )}

              {!isValidatingDelivery && (validationStatus === 'in_zone' || validationStatus === 'module_disabled') && (
                <div className="flex items-center gap-2 text-green-500 text-sm">
                  <CheckCircle className="w-4 h-4" />
                  {t('modals.addCustomer.deliveryAvailable')}
                </div>
              )}

              {!isValidatingDelivery && validationStatus !== 'in_zone' && (
                <div className={`flex items-center gap-2 text-sm ${validationStatus === 'unverified_offline' ? 'text-yellow-700 dark:text-yellow-400' : 'text-red-500'}`}>
                  <AlertTriangle className={`w-4 h-4 ${validationStatus === 'unverified_offline' ? 'text-yellow-500' : ''}`} />
                  <span>
                    {validationResult.message
                      || (validationStatus === 'requires_selection'
                        ? t('modals.addCustomer.selectAddressForValidation', 'Select a real address from suggestions to validate delivery.')
                        : t('modals.addCustomer.addressOutsideArea'))}
                  </span>
                </div>
              )}

              <AnimatePresence initial={false}>

                {(validationStatus === 'out_of_zone' || validationStatus === 'unverified_offline') && (
                <motion.div {...revealMotion} key="reveal-5" className="pos-glass-form-card p-3! space-y-2">
                  <label className="flex min-h-touch items-center gap-2 text-sm liquid-glass-modal-text">
                    <input
                      type="checkbox"
                      className="h-5 w-5 shrink-0 accent-yellow-400"
                      checked={overrideApplied}
                      onChange={(e) => setOverrideApplied(e.target.checked)}
                    />
                    {validationStatus === 'out_of_zone'
                      ? t('modals.addCustomer.acceptOutOfZone', 'Accept out-of-zone delivery')
                      : t('modals.addCustomer.acceptOfflineUnverified', 'Accept offline unverified delivery')}
                  </label>
                  <textarea
                    value={overrideReason}
                    onChange={(e) => setOverrideReason(e.target.value)}
                    placeholder={t('modals.addCustomer.overrideReasonPlaceholder', 'Add override reason (minimum 6 characters)')}
                    rows={2}
                    className={`${editCustomerInputClass} px-3 resize-none`}
                  />
                </motion.div>
                )}
              </AnimatePresence>
            </motion.div>
            )}
          </AnimatePresence>

          <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
            <div>
              <label htmlFor={`${fieldId}-delivery_floor`} className="block text-sm font-semibold mb-1.5">
                {t('modals.addCustomer.floorLabel')}
              </label>
              <input
                type="text"
                id={`${fieldId}-delivery_floor`}
                value={customerInfo.delivery_floor || ''}
                onChange={(e) => handleInputChange('delivery_floor', e.target.value)}
                placeholder={mixed('delivery_floor') ? t('modals.editCustomer.mixed', 'Different values') : t('modals.addCustomer.floorPlaceholder')}
                required
                aria-required="true"
                className={editCustomerInputClass}
              />
            </div>

            <div>
              <label htmlFor={`${fieldId}-name_on_ringer`} className="block text-sm font-semibold mb-1.5">
                {t('modals.addCustomer.nameOnRingerLabel')}
              </label>
              <input
                type="text"
                id={`${fieldId}-name_on_ringer`}
                value={customerInfo.name_on_ringer || ''}
                onChange={(e) => handleInputChange('name_on_ringer', e.target.value)}
                placeholder={mixed('name_on_ringer') ? t('modals.editCustomer.mixed', 'Different values') : t('modals.addCustomer.nameOnRingerPlaceholder')}
                required
                aria-required="true"
                className={editCustomerInputClass}
              />
            </div>
          </div>

          <div>
            <label htmlFor={`${fieldId}-notes`} className="block text-sm font-semibold mb-1.5">
              {t('modals.editCustomer.specialNotes')}
            </label>
            <textarea
              id={`${fieldId}-notes`}
              value={customerInfo.notes || ''}
              onChange={(e) => handleInputChange('notes', e.target.value)}
              placeholder={mixed('notes') ? t('modals.editCustomer.mixed', 'Different values') : t('modals.editCustomer.specialNotesPlaceholder')}
              rows={2}
              className={`${editCustomerInputClass} resize-none`}
            />
          </div>
        </div>
      </div>
    </LiquidGlassModal>
  );
};

export default EditCustomerInfoModal;
