import React, { memo } from 'react';
import { useModules } from '../../contexts/module-context';
import { OrderWorkspace } from './OrderWorkspace';

export const ServiceDashboard = memo(function ServiceDashboard({ className }: { className?: string }) {
  const { businessType } = useModules();
  return <OrderWorkspace category="service" businessType={businessType} className={className} />;
});

export default ServiceDashboard;
