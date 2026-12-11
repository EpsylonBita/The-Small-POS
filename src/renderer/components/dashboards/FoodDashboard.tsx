import React, { memo } from 'react';
import { OrderWorkspace } from './OrderWorkspace';

export const FoodDashboard = memo(function FoodDashboard({ className }: { className?: string }) {
  return <OrderWorkspace category="food" className={className} />;
});

export default FoodDashboard;
