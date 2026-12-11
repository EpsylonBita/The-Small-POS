import React, { useEffect, useState } from 'react';
import { getBridge } from '../../../lib';
import { useOrderStore } from '../../hooks/useOrderStore';
import { OrderConflictBanner } from '../OrderConflictBanner';
import { OrderDashboard } from '../OrderDashboard';
import OrderFlow from '../OrderFlow';

interface OrderWorkspaceProps {
  category: 'food' | 'service' | 'product';
  businessType?: string | null;
  className?: string;
}

// Keep the tabs mounted even when the order list is empty. Each tab owns its summary.
export function OrderWorkspace({ category, businessType, className = '' }: OrderWorkspaceProps) {
  const { initializeOrders, conflicts } = useOrderStore();
  const [scanTarget, setScanTarget] = useState<HTMLDivElement | null>(null);
  const isRetail = category === 'product';

  useEffect(() => {
    initializeOrders();
  }, [initializeOrders]);

  const handleResolveConflict = async (conflictId: string, strategy: string) => {
    await getBridge().orders.resolveConflict(conflictId, strategy);
  };

  return (
    <div
      className={`flex h-full min-h-0 flex-col gap-4 overflow-hidden p-4 md:gap-6 md:p-6 ${className}`}
      data-testid={`${category}-dashboard`}
      data-business-category={category}
      data-business-type={businessType ?? undefined}
    >
      {conflicts.length > 0 && (
        <OrderConflictBanner conflicts={conflicts} onResolve={handleResolveConflict} />
      )}
      <OrderDashboard className="flex-1" retailScanRef={isRetail ? setScanTarget : undefined} />
      {/* Keep checkout mounted independently of the toolbar, including during refreshes. */}
      <OrderFlow
        forceRetailMode={isRetail}
        retailScanTarget={scanTarget}
        showFab={false}
        restoreDraftOnMount={false}
      />
    </div>
  );
}
