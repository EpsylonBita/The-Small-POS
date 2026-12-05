import React, { memo } from 'react';
import { useTranslation } from 'react-i18next';
import DeliveryPage from '../../DeliveryPage';
import { solidButton } from '../../../components/settings/SettingsKit';
import { useModules } from '../../../contexts/module-context';
import { useNavigationSafe } from '../../../contexts/navigation-context';

/**
 * DeliveryView - Delivery order management for POS
 *
 * Full-featured delivery management with:
 * - Active deliveries list
 * - Driver assignment
 * - Status tracking (pending → assigned → picked_up → in_transit → delivered)
 * - Real-time updates
 *
 * @since 2.3.0
 */
export const DeliveryView: React.FC = memo(() => {
  const { t } = useTranslation();
  const { isModuleEnabled } = useModules();
  const navigation = useNavigationSafe();
  if (!navigation || !isModuleEnabled('delivery_dispatch')) return <DeliveryPage />;

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="mx-6 mt-4 flex justify-end">
        <button type="button" className={solidButton()} onClick={() => navigation.navigateTo('delivery_dispatch')}>
          {t('deliveryDispatch.title')}
        </button>
      </div>
      <div className="min-h-0 flex-1"><DeliveryPage /></div>
    </div>
  );
});

DeliveryView.displayName = 'DeliveryView';

export default DeliveryView;
