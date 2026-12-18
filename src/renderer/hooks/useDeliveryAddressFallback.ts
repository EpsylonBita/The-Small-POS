import { useEffect, useState } from 'react';
import { getBridge } from '../../lib';
import { deliveryAddressLine, readDeliveryText } from '../../../../shared/utils/delivery-address-display';

interface AddressFallback {
  orderId: string;
  phone: string;
  address: string;
  city: string;
  postalCode: string;
}

// Only legacy deliveries without a saved line need a customer lookup. Discard
// stale results immediately if the modal changes orders while a read is pending.
export function useDeliveryAddressFallback(orderId: string, phone: string, enabled: boolean) {
  const [result, setResult] = useState<AddressFallback | null>(null);
  const lookup = enabled && !!phone;
  useEffect(() => {
    if (!lookup) return;
    let cancelled = false;
    async function resolve() {
      let address = '';
      let city = '';
      let postalCode = '';
      try {
        const customer = await getBridge().customers.lookupByPhone(phone) as any;
        const entries = Array.isArray(customer?.addresses) ? customer.addresses : [];
        const preferred = entries.find((entry: any) => entry?.is_default) ?? entries[0];
        const source = deliveryAddressLine(preferred) ? preferred : customer?.address;
        address = deliveryAddressLine(source);
        city = readDeliveryText(source?.city);
        postalCode = readDeliveryText(source?.postal_code, source?.postalCode);
      } catch {
        // The order is still usable offline without a customer record.
      }
      if (!cancelled) setResult({ orderId, phone, address, city, postalCode });
    }
    void resolve();
    return () => { cancelled = true; };
  }, [lookup, orderId, phone]);
  return lookup && result?.orderId === orderId && result.phone === phone ? result : null;
}
