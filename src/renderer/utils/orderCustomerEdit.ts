import type { EditCustomerInfoFormData } from '../components/modals/EditCustomerInfoModal';
import { toValidLatLng } from './coordinates';
import { resolvePersistedCustomerId } from './persisted-customer-id';
import { parseSpecialAddressInput } from './specialAddress';

const text = (...values: unknown[]): string => values.find(value => typeof value === 'string' && value.trim()) as string || '';
const trimmed = (value: unknown): string => typeof value === 'string' ? value.trim() : '';

type CustomerDestination = Pick<EditCustomerInfoFormData, 'address' | 'city' | 'postal_code'>;

/** Destination identity excludes contact/access instructions such as floor and bell. */
export function isSameCustomerEditDestination(a: CustomerDestination, b: CustomerDestination): boolean {
  return ['address', 'city', 'postal_code'].every(key => trimmed(a[key as keyof typeof a]) === trimmed(b[key as keyof typeof b]));
}

/** Read only the order's own location or its exact linked customer-address row. */
export function orderCustomerEditSnapshot(order: any): EditCustomerInfoFormData {
  const nested = [order?.deliveryAddress, order?.delivery_address, order?.address].find(value => value && typeof value === 'object');
  const address = text(order?.deliveryAddress, order?.delivery_address, order?.address, nested?.street_address, nested?.street, nested?.address);
  const city = text(order?.deliveryCity, order?.delivery_city, nested?.city);
  const postal = text(order?.deliveryPostalCode, order?.delivery_postal_code, order?.postalCode, order?.postal_code, nested?.postal_code);
  const customerId = resolvePersistedCustomerId(order?.customer_id, order?.customerId);
  const addressId = order?.delivery_address_id ?? order?.deliveryAddressId ?? null;
  const customer = order?.customer;
  const linked = customerId && customer?.id === customerId && addressId
    ? customer.addresses?.find((row: any) => row.id === addressId && (!row.customer_id || row.customer_id === customerId))
    : null;
  const matches = (row: any) => row && trimmed(text(row.street_address, row.street, row.address)) === trimmed(address) &&
    (!city || trimmed(row.city) === trimmed(city)) && (!postal || trimmed(row.postal_code) === trimmed(postal));
  const point = toValidLatLng(order?.coordinates, order?.deliveryLatitude ?? order?.delivery_latitude ?? order?.latitude,
    order?.deliveryLongitude ?? order?.delivery_longitude ?? order?.longitude) ??
    (matches(nested) ? toValidLatLng(nested.coordinates, nested.latitude, nested.longitude) : null) ??
    (matches(linked) ? toValidLatLng(linked.coordinates, linked.latitude, linked.longitude) : null);
  return {
    customerId, addressId, orderType: order?.order_type ?? order?.orderType,
    expectedVersion: order?.remote_version ?? order?.remoteVersion ?? order?.version,
    expectedLocalVersion: order?.version,
    name: text(order?.customerName, order?.customer_name), phone: text(order?.customerPhone, order?.customer_phone),
    address, city, postal_code: postal,
    delivery_floor: text(order?.deliveryFloor, order?.delivery_floor, nested?.floor_number, nested?.floor),
    name_on_ringer: text(order?.nameOnRinger, order?.name_on_ringer, nested?.name_on_ringer, nested?.nameOnRinger),
    notes: text(order?.deliveryNotes, order?.delivery_notes, order?.specialInstructions, order?.special_instructions, order?.notes),
    coordinates: point, latitude: point?.lat ?? null, longitude: point?.lng ?? null,
    addressFingerprint: order?.deliveryAddressFingerprint ?? order?.delivery_address_fingerprint ??
      (matches(nested) ? nested.address_fingerprint : null) ?? (matches(linked) ? linked.address_fingerprint : null) ?? null,
  };
}

const editableFields = ['name', 'phone', 'address', 'city', 'postal_code', 'delivery_floor', 'name_on_ringer', 'notes'] as const;

export function hasCustomerEditChanges(info: EditCustomerInfoFormData, initial: EditCustomerInfoFormData) {
  return editableFields.some(key => trimmed(info[key]) !== trimmed(initial[key]));
}

export function customerEditSelection(rows: EditCustomerInfoFormData[]): EditCustomerInfoFormData {
  if (rows.length === 1) return rows[0];
  const mixed = editableFields.filter(key => rows.some(row => trimmed(row[key]) !== trimmed(rows[0][key])));
  const selection: EditCustomerInfoFormData = {
    name: '', phone: '', address: '', mixed, targets: rows,
    orderType: rows.some(row => row.orderType === 'delivery') ? 'delivery' : 'pickup',
  };
  for (const key of editableFields) selection[key] = mixed.includes(key) ? '' : rows[0]?.[key] ?? '';
  return selection;
}

export function mergedCustomerDestination(info: EditCustomerInfoFormData, original: EditCustomerInfoFormData, selection: EditCustomerInfoFormData) {
  const field = (key: 'address' | 'city' | 'postal_code') =>
    trimmed(info[key]) === trimmed(selection[key]) ? trimmed(original[key]) : trimmed(info[key]);
  return { address: field('address'), city: field('city'), postal_code: field('postal_code') };
}

export function customerInfoEditUpdate(info: EditCustomerInfoFormData, original: EditCustomerInfoFormData, selection?: EditCustomerInfoFormData | null) {
  const bulk = !!selection?.mixed;
  const changed = (key: typeof editableFields[number]) => !bulk ||
    (trimmed(info[key]) !== trimmed(selection[key]) && trimmed(info[key]) !== trimmed(original[key]));
  const destination = bulk ? mergedCustomerDestination(info, original, selection) : info;
  const sameDestination = bulk ? isSameCustomerEditDestination(destination, original)
    : info.destinationChanged === false || (info.destinationChanged !== true && isSameCustomerEditDestination(info, original));
  const location = bulk ? info.locations?.get(original) : info;
  const point = toValidLatLng(location?.coordinates, location?.latitude, location?.longitude);
  // The editor corrects the linked customer's contact; it never re-links the
  // order. Without the id the server was asked to create a customer for a
  // phone that already belonged to this one and refused the edit (06/10/2026).
  const customerId = resolvePersistedCustomerId(original.customerId);
  return {
    expectedVersion: original.expectedVersion ?? info.expectedVersion,
    ...(original.expectedLocalVersion === undefined ? {} : { expectedLocalVersion: original.expectedLocalVersion }),
    ...(customerId && changed('name') && changed('phone') ? { customerId } : {}),
    ...(changed('name') ? { customerName: info.name.trim() } : {}),
    ...(changed('phone') ? { customerPhone: info.phone.trim() } : {}),
    ...(changed('address') ? { deliveryAddress: info.destinationChanged === false ? original.address.trim() : info.address.trim() } : {}),
    ...(changed('delivery_floor') ? { deliveryFloor: info.delivery_floor?.trim() || null } : {}),
    ...(changed('name_on_ringer') ? { nameOnRinger: info.name_on_ringer?.trim() || null } : {}),
    ...(changed('notes') ? { deliveryNotes: info.notes?.trim() || null } : {}),
    // Missing renderer coordinates are not permission to erase the native
    // destination. Metadata-only saves carry no location or financial write.
    ...(!sameDestination ? {
      ...(changed('city') ? { deliveryCity: destination.city?.trim() || null } : {}),
      ...(changed('postal_code') ? { deliveryPostalCode: destination.postal_code?.trim() || null } : {}),
      ...(!bulk || original.addressId ? { deliveryAddressId: location?.addressId ?? null } : {}),
      ...(!bulk || point || original.coordinates || original.latitude != null || original.longitude != null
        ? { deliveryLatitude: point?.lat ?? null, deliveryLongitude: point?.lng ?? null } : {}),
      ...(!bulk || location?.addressFingerprint || original.addressFingerprint
        ? { deliveryAddressFingerprint: location?.addressFingerprint ?? null } : {}),
      ...(bulk ? { deliveryZoneId: null } : {}),
    } : {}),
  };
}

/** Preserve a selected/frozen destination's proof only for the street being saved. */
export function orderCreateDeliveryLocation(destination: { address: string | null; city: string | null; postal: string | null }, selected: any, zone?: any) {
  const street = text(selected?.street_address, selected?.street, selected?.address);
  const matches = selected && typeof selected === 'object' && trimmed(street) === trimmed(destination.address) &&
    (!destination.city || trimmed(selected.city) === trimmed(destination.city)) &&
    (!destination.postal || trimmed(selected.postal_code ?? selected.postalCode) === trimmed(destination.postal));
  if (!matches || parseSpecialAddressInput(street).shouldSkipZoneValidation) return {};
  const point = toValidLatLng(selected.coordinates, selected.latitude, selected.longitude);
  return {
    delivery_address_id: resolvePersistedCustomerId(selected.id),
    delivery_latitude: point?.lat ?? null, delivery_longitude: point?.lng ?? null,
    delivery_address_fingerprint: selected.address_fingerprint ?? selected.addressFingerprint ?? null,
    delivery_zone_id: zone?.zone?.id ?? null,
    zone_name: zone?.zone?.name ?? null,
    estimated_delivery_time: zone?.zone?.estimatedTime ?? null,
  };
}
