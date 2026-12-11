import React, { memo } from 'react';
import { OrderWorkspace } from './OrderWorkspace';

export const ProductDashboard = memo(function ProductDashboard({ className }: { className?: string }) {
  return <OrderWorkspace category="product" className={className} />;
});

export default ProductDashboard;
