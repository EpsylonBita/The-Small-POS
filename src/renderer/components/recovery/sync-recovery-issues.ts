import type {
  DiagnosticsLastParitySync,
  DiagnosticsSystemHealth,
  RecoveryActionDescriptor,
  RecoveryKnownSolution,
  RecoveryIssue,
  SyncFinancialIntegrityIssue,
  SyncFinancialIntegrityResponse,
  SyncFinancialQueueItem,
  UnsettledPaymentBlocker,
} from '../../../lib';
import type { SyncQueueItem } from '../../../../../shared/pos/sync-queue-types';
import { parseQueueTimestampMs } from '../../../../../shared/pos/health/queue-classification';
import { unitShiftsQueueReasonNames } from '../../../lib/unit-shifts-queue-reason';

/**
 * Turns one payment blocker into the operator's own language.
 *
 * The checkout-blocker card renders `{{reasonText}}` / `{{suggestedFix}}`, and
 * those are the desktop classifier's English. Live, 17/09/2026: a Greek shift
 * checkout read «The platform settles this order, but EUR 6.50 is recorded as
 * cash/card in the till.» A UI caller passes this so the card says it in Greek;
 * without it the English sentence is still shown, which is what non-UI callers
 * and the tests want.
 */
export type PaymentBlockerLocalizer = (
  blocker: UnsettledPaymentBlocker,
) => { reason: string; fix: string };

interface BuildSyncRecoveryIssuesInput {
  systemHealth: DiagnosticsSystemHealth | null;
  lastParitySync?: DiagnosticsLastParitySync | null;
  parityItems?: SyncQueueItem[];
  financialItems?: SyncFinancialQueueItem[];
  integrity?: SyncFinancialIntegrityResponse | null;
  localizePaymentBlocker?: PaymentBlockerLocalizer;
}

export type DesktopRecoveryIssue = RecoveryIssue & {
  businessEventKey?: string;
  collectorIssueIds?: string[];
  /** Presentation only. Diagnostics retain the full payment issue. */
  orderWaitUntilMs?: number;
};

export interface BuildSyncRecoveryIssuesResult {
  issues: DesktopRecoveryIssue[];
  counts: {
    blocking: number;
    recovering: number;
    total: number;
  };
}

const MODULE_LABELS: Record<string, string> = {
  orders: 'Orders',
  customers: 'Customers',
  shifts: 'Shifts',
  financial: 'Financial',
  z_report: 'Z-report',
  loyalty: 'Loyalty',
};

const LEGACY_FINANCIAL_PARITY_TABLES = new Set(['payments', 'payment_adjustments']);
const WAITING_PARENT_BLOCKING_AGE_MS = 10 * 60 * 1000;

interface RecoveryRecipeDefinition extends RecoveryKnownSolution {
  actionId: string;
  cooldownMs?: number;
  attemptCap?: number;
}

export const RECOVERY_RECIPES = {
  resendOrderCustomerCorrection: {
    recipeId: 'order-customer-correction.resend',
    version: 1,
    actionId: 'resendOrderCustomerCorrection',
    labelKey: 'recovery.recipes.orderCustomerCorrection.resend',
    explanationKey: 'recovery.recipes.orderCustomerCorrection.resendExplanation',
    verificationKey: 'recovery.recipes.orderCustomerCorrection.pending',
    requiresSnapshot: true,
  },
  keepServerOrderCustomerDetails: {
    recipeId: 'order-customer-correction.keep-server',
    version: 1,
    actionId: 'keepServerOrderCustomerDetails',
    labelKey: 'recovery.recipes.orderCustomerCorrection.keep',
    explanationKey: 'recovery.recipes.orderCustomerCorrection.keepExplanation',
    verificationKey: 'recovery.recipes.orderCustomerCorrection.confirmed',
    requiresSnapshot: true,
  },
  restoreLastKnownPrinterBrand: {
    recipeId: 'printer.restore_last_known_brand',
    version: 1,
    actionId: 'restoreLastKnownPrinterBrand',
    labelKey: 'recovery.recipes.restoreLastKnownPrinterBrand.label',
    explanationKey: 'recovery.recipes.restoreLastKnownPrinterBrand.explanation',
    verificationKey: 'recovery.recipes.restoreLastKnownPrinterBrand.verification',
    requiresSnapshot: true,
    cooldownMs: 300_000,
    attemptCap: 3,
  },
  checkoutPaymentOpenPayment: {
    recipeId: 'checkout-payment-blocker.open-payment',
    version: 1,
    actionId: 'openOrderPaymentFix',
    labelKey: 'recovery.recipes.checkoutPaymentOpenPayment.label',
    explanationKey: 'recovery.recipes.checkoutPaymentOpenPayment.explanation',
    verificationKey: 'recovery.recipes.checkoutPaymentOpenPayment.verification',
    requiresSnapshot: false,
  },
  paymentTotalConflictRepair: {
    recipeId: 'payment-total-conflict.repair',
    version: 1,
    actionId: 'repairPaymentTotalConflict',
    labelKey: 'recovery.recipes.paymentTotalConflictRepair.label',
    explanationKey: 'recovery.recipes.paymentTotalConflictRepair.explanation',
    verificationKey: 'recovery.recipes.paymentTotalConflictRepair.verification',
    requiresSnapshot: true,
  },
  invalidDriverOrderUpdateRepair: {
    recipeId: 'invalid-driver-order-update.repair',
    version: 1,
    actionId: 'repairInvalidDriverOrderUpdate',
    labelKey: 'recovery.recipes.invalidDriverOrderUpdateRepair.label',
    explanationKey: 'recovery.recipes.invalidDriverOrderUpdateRepair.explanation',
    verificationKey: 'recovery.recipes.invalidDriverOrderUpdateRepair.verification',
    requiresSnapshot: true,
  },
  orderUpdateReplayRepair: {
    recipeId: 'order-update-replay-blockers.repair',
    version: 1,
    actionId: 'repairOrderUpdateReplayBlockers',
    labelKey: 'recovery.recipes.orderUpdateReplayRepair.label',
    explanationKey: 'recovery.recipes.orderUpdateReplayRepair.explanation',
    verificationKey: 'recovery.recipes.orderUpdateReplayRepair.verification',
    requiresSnapshot: true,
  },
  catalogAvailabilityRetry: {
    recipeId: 'catalog-availability.retry',
    version: 1,
    actionId: 'retryParityItem',
    labelKey: 'recovery.recipes.catalogAvailabilityRetry.label',
    explanationKey: 'recovery.recipes.catalogAvailabilityRetry.explanation',
    verificationKey: 'recovery.recipes.catalogAvailabilityRetry.verification',
    requiresSnapshot: false,
  },
  legacyFinancialBulkClear: {
    recipeId: 'legacy-financial-parity-orphans.bulk-clear',
    version: 1,
    actionId: 'clearAllLegacyFinancialOrphans',
    labelKey: 'recovery.recipes.legacyFinancialBulkClear.label',
    explanationKey: 'recovery.recipes.legacyFinancialBulkClear.explanation',
    verificationKey: 'recovery.recipes.legacyFinancialBulkClear.verification',
    requiresSnapshot: true,
  },
  platformHeldDrawerRowRepair: {
    recipeId: 'platform-settlement-mismatch.void-drawer-and-settle',
    version: 1,
    actionId: 'repairPlatformSettlementMismatch',
    labelKey: 'recovery.recipes.platformHeldDrawerRowRepair.label',
    explanationKey: 'recovery.recipes.platformHeldDrawerRowRepair.explanation',
    verificationKey: 'recovery.recipes.platformHeldDrawerRowRepair.verification',
    requiresSnapshot: true,
  },
  platformSettlementSettle: {
    recipeId: 'platform-settlement-missing.settle-from-disposition',
    version: 1,
    actionId: 'settlePlatformOrder',
    labelKey: 'recovery.recipes.platformSettlementSettle.label',
    explanationKey: 'recovery.recipes.platformSettlementSettle.explanation',
    verificationKey: 'recovery.recipes.platformSettlementSettle.verification',
    requiresSnapshot: true,
  },
  duplicateCustomerConflictResolve: {
    recipeId: 'duplicate-customer-conflict.adopt-server-record',
    version: 1,
    actionId: 'resolveDuplicateCustomerConflict',
    labelKey: 'recovery.recipes.duplicateCustomerConflictResolve.label',
    explanationKey: 'recovery.recipes.duplicateCustomerConflictResolve.explanation',
    verificationKey: 'recovery.recipes.duplicateCustomerConflictResolve.verification',
    requiresSnapshot: true,
  },
  customerAddressDefaultConflictRepair: {
    recipeId: 'customer-address-default-conflict.repair',
    version: 1,
    actionId: 'retryParityItem',
    labelKey: 'recovery.recipes.customerAddressDefaultConflictRepair.label',
    explanationKey: 'recovery.recipes.customerAddressDefaultConflictRepair.explanation',
    verificationKey: 'recovery.recipes.customerAddressDefaultConflictRepair.verification',
    requiresSnapshot: true,
  },
} as const satisfies Record<string, RecoveryRecipeDefinition>;

export function customerCorrectionIssue(notice: import('../../../lib/order-sync-notices').OrderSyncNotice): RecoveryIssue {
  const actions = [RECOVERY_RECIPES.resendOrderCustomerCorrection, RECOVERY_RECIPES.keepServerOrderCustomerDetails]
    .filter(recipe => notice.state !== 'pending' && notice.actions.includes(recipe.actionId))
    .map((recipe, index): RecoveryActionDescriptor => ({ id: recipe.actionId, labelKey: recipe.labelKey,
      descriptionKey: recipe.explanationKey, recipeId: recipe.recipeId, recipeVersion: recipe.version,
      requiresSnapshot: true, requiresOnline: true, confirmationRequired: false, safetyLevel: 'safe', recommended: index === 0 }));
  return { id: `customer-correction:${notice.queueId}`, code: 'customer_correction_refused', severity: 'warning',
    status: notice.state === 'pending' ? 'recovering' : 'blocking', entityType: 'order', entityId: notice.queueId,
    orderId: notice.orderId, orderNumber: notice.orderNumber, titleKey: 'recovery.recipes.orderCustomerCorrection.title',
    summaryKey: 'recovery.recipes.orderCustomerCorrection.summary', guidanceKey: notice.state === 'pending' ? 'recovery.recipes.orderCustomerCorrection.pending' : 'recovery.recipes.orderCustomerCorrection.guidance',
    params: { queueId: notice.queueId }, actions,
    knownSolution: { ...RECOVERY_RECIPES.resendOrderCustomerCorrection } };
}

/** Focus existing guided recovery on an order. A waiting payment can have no
 * failed-row recipe yet; keep guidance visible instead of claiming healthy. */
export function orderRecoveryIssues(issues: RecoveryIssue[], orderId: string,
  notices: import('../../../lib/order-sync-notices').OrderSyncNotice[], parityItems: SyncQueueItem[], financialItems: SyncFinancialQueueItem[]): RecoveryIssue[] {
  const related = issues.filter(issue => issue.orderId === orderId || issue.entityId === orderId || issue.params?.sampleRecordId === orderId ||
    parityItems.some(item => item.id === issue.entityId || item.id === issue.params?.sampleItemId || item.recordId === issue.entityId) ||
    financialItems.some(item => item.queueId === issue.queueId || item.entityId === issue.entityId));
  if (related.length || !notices.some(notice => notice.orderId === orderId)) { return related; }
  const notice = notices.find(notice => notice.orderId === orderId)!;
  return [{ id: `order-guidance:${orderId}`, code: notice.kind, entityType: 'order', entityId: orderId, orderId,
    orderNumber: notice.orderNumber, severity: 'warning', status: 'blocking', titleKey: 'orderSyncNotice.needsAction',
    summaryKey: `orderSyncNotice.${notice.kind}`, guidanceKey: 'orderSyncNotice.guided', actions: [createContactDevAction()] }];
}

const knownSolutionFromRecipe = (
  recipe: RecoveryRecipeDefinition,
): RecoveryKnownSolution => ({
  recipeId: recipe.recipeId,
  version: recipe.version,
  labelKey: recipe.labelKey,
  explanationKey: recipe.explanationKey,
  verificationKey: recipe.verificationKey,
  requiresSnapshot: recipe.requiresSnapshot,
});

const withRecipe = <T extends RecoveryActionDescriptor>(
  action: T,
  recipe: RecoveryRecipeDefinition,
): T => ({
  ...action,
  recommended: true,
  descriptionKey: action.descriptionKey ?? recipe.explanationKey,
  recipeId: recipe.recipeId,
  recipeVersion: recipe.version,
  requiresSnapshot: recipe.requiresSnapshot,
});

const withKnownSolution = <T extends RecoveryIssue>(
  issue: T,
  recipe: RecoveryRecipeDefinition,
): T => ({
  ...issue,
  knownSolution: knownSolutionFromRecipe(recipe),
  actions: issue.actions.map((action) =>
    action.id === recipe.actionId ? withRecipe(action, recipe) : action,
  ),
});

const createAction = (
  id: string,
  labelKey: string,
  options: Partial<RecoveryActionDescriptor> = {},
): RecoveryActionDescriptor => ({
  id,
  labelKey,
  descriptionKey: options.descriptionKey,
  recommended: options.recommended ?? false,
  safetyLevel: options.safetyLevel ?? 'safe',
  requiresOnline: options.requiresOnline ?? false,
  requiresSnapshot: options.requiresSnapshot ?? !['openConnectionSettings', 'openOrderPaymentFix', 'contactDev', 'validatePendingOrders', 'runParitySyncNow', 'restoreLastKnownPrinterBrand'].includes(id),
  recipeId: options.recipeId,
  recipeVersion: options.recipeVersion,
  confirmationRequired: options.confirmationRequired ?? false,
  confirmTitleKey: options.confirmTitleKey,
  confirmMessageKey: options.confirmMessageKey,
  confirmCheckboxKey: options.confirmCheckboxKey,
  routeTarget: options.routeTarget ?? null,
});

const createContactDevAction = (): RecoveryActionDescriptor =>
  createAction('contactDev', 'sync.healthModal.actions.sendSupport', {
    descriptionKey: 'recovery.actions.contactDev.description',
  });

const createOpenConnectionSettingsAction = (): RecoveryActionDescriptor =>
  createAction('openConnectionSettings', 'recovery.actions.openConnectionSettings.label', {
    routeTarget: { screen: 'connectionSettings' },
  });

const createRunParitySyncAction = (): RecoveryActionDescriptor =>
  createAction('runParitySyncNow', 'recovery.actionStatus.sendWaiting', {
    requiresOnline: true,
  });

const createRetryParityItemAction = (): RecoveryActionDescriptor =>
  createAction('retryParityItem', 'recovery.actionStatus.sendRecord', { requiresOnline: true, requiresSnapshot: true });

const createRetryCustomerAddressDefaultAction = (): RecoveryActionDescriptor =>
  withRecipe(
    createAction('retryParityItem', 'recovery.actions.retryCustomerAddressDefault.label', {
      descriptionKey: 'recovery.actions.retryCustomerAddressDefault.description',
      recommended: true,
      requiresOnline: true,
      requiresSnapshot: true,
    }),
    RECOVERY_RECIPES.customerAddressDefaultConflictRepair,
  );

const createRepairPlatformHeldDrawerRowAction = (
  blocker: UnsettledPaymentBlocker,
): RecoveryActionDescriptor =>
  withRecipe(
    createAction(
      'repairPlatformSettlementMismatch',
      'recovery.actions.repairPlatformSettlementMismatch.label',
      {
        descriptionKey: 'recovery.actions.repairPlatformSettlementMismatch.description',
        recommended: true,
        requiresOnline: false,
        requiresSnapshot: true,
        safetyLevel: 'destructive_local',
        confirmationRequired: true,
        confirmTitleKey: 'recovery.actions.repairPlatformSettlementMismatch.confirmTitle',
        confirmMessageKey: 'recovery.actions.repairPlatformSettlementMismatch.confirmMessage',
        confirmCheckboxKey: 'recovery.actions.repairPlatformSettlementMismatch.confirmCheckbox',
        routeTarget: {
          screen: 'orderPayment',
          orderId: blocker.orderId,
          orderNumber: blocker.orderNumber,
        },
      },
    ),
    RECOVERY_RECIPES.platformHeldDrawerRowRepair,
  );

const createSettlePlatformOrderAction = (
  blocker: UnsettledPaymentBlocker,
): RecoveryActionDescriptor =>
  withRecipe(
    createAction('settlePlatformOrder', 'recovery.actions.settlePlatformOrder.label', {
      descriptionKey: 'recovery.actions.settlePlatformOrder.description',
      recommended: true,
      requiresOnline: false,
      requiresSnapshot: true,
      safetyLevel: 'destructive_local',
      confirmationRequired: true,
      confirmTitleKey: 'recovery.actions.settlePlatformOrder.confirmTitle',
      confirmMessageKey: 'recovery.actions.settlePlatformOrder.confirmMessage',
      confirmCheckboxKey: 'recovery.actions.settlePlatformOrder.confirmCheckbox',
      routeTarget: { screen: 'orderPayment', orderId: blocker.orderId, orderNumber: blocker.orderNumber },
    }),
    RECOVERY_RECIPES.platformSettlementSettle,
  );

// Salon #95: a staff decision at the till (the #84 confirmation), so a plain Health action, not a shipped recipe:
// no remote or automatic remedy may confirm a booking outside the schedule.
const createConfirmAppointmentScheduleAction = (): RecoveryActionDescriptor =>
  createAction(
    'confirmAppointmentScheduleAndResend',
    'recovery.actions.confirmAppointmentScheduleAndResend.label',
    {
      descriptionKey: 'recovery.actions.confirmAppointmentScheduleAndResend.description',
      recommended: true,
      requiresOnline: true,
      requiresSnapshot: true,
      safetyLevel: 'safe',
    },
  );

const createResolveDuplicateCustomerAction = (): RecoveryActionDescriptor =>
  withRecipe(
    createAction(
      'resolveDuplicateCustomerConflict',
      'recovery.actions.resolveDuplicateCustomerConflict.label',
      {
        descriptionKey: 'recovery.actions.resolveDuplicateCustomerConflict.description',
        recommended: true,
        requiresOnline: true,
        requiresSnapshot: true,
        safetyLevel: 'destructive_local',
        confirmationRequired: true,
        confirmTitleKey: 'recovery.actions.resolveDuplicateCustomerConflict.confirmTitle',
        confirmMessageKey: 'recovery.actions.resolveDuplicateCustomerConflict.confirmMessage',
        confirmCheckboxKey: 'recovery.actions.resolveDuplicateCustomerConflict.confirmCheckbox',
      },
    ),
    RECOVERY_RECIPES.duplicateCustomerConflictResolve,
  );

const createRetryCatalogAvailabilityAction = (): RecoveryActionDescriptor =>
  createAction('retryParityItem', 'recovery.actions.retryCatalogAvailabilitySync.label', {
    descriptionKey: 'recovery.actions.retryCatalogAvailabilitySync.description',
    recommended: true,
    requiresOnline: true,
  });

const createRetryParityModuleAction = (): RecoveryActionDescriptor =>
  createAction('retryParityModule', 'recovery.actions.retryParityModule.label', { requiresSnapshot: true, requiresOnline: true });

const createRepairPaymentTotalConflictAction = (): RecoveryActionDescriptor =>
  withRecipe(
    createAction(
      'repairPaymentTotalConflict',
      'recovery.actions.repairPaymentTotalConflict.label',
      {
        descriptionKey: 'recovery.actions.repairPaymentTotalConflict.description',
        recommended: true,
        requiresOnline: true,
        requiresSnapshot: true,
      },
    ),
    RECOVERY_RECIPES.paymentTotalConflictRepair,
  );

const createRepairInvalidDriverOrderUpdateAction = (): RecoveryActionDescriptor =>
  withRecipe(
    createAction(
      'repairInvalidDriverOrderUpdate',
      'recovery.actions.repairInvalidDriverOrderUpdate.label',
      {
        descriptionKey: 'recovery.actions.repairInvalidDriverOrderUpdate.description',
        recommended: true,
        requiresOnline: true,
        requiresSnapshot: true,
      },
    ),
    RECOVERY_RECIPES.invalidDriverOrderUpdateRepair,
  );

const createRepairOrderUpdateReplayBlockersAction = (): RecoveryActionDescriptor =>
  withRecipe(
    createAction(
      'repairOrderUpdateReplayBlockers',
      'recovery.actions.repairOrderUpdateReplayBlockers.label',
      {
        descriptionKey: 'recovery.actions.repairOrderUpdateReplayBlockers.description',
        recommended: true,
        requiresOnline: true,
        requiresSnapshot: true,
        confirmationRequired: true,
        confirmTitleKey: 'recovery.actions.repairOrderUpdateReplayBlockers.confirmTitle',
        confirmMessageKey: 'recovery.actions.repairOrderUpdateReplayBlockers.confirmMessage',
      },
    ),
    RECOVERY_RECIPES.orderUpdateReplayRepair,
  );

const createRetrySyncAction = (): RecoveryActionDescriptor =>
  createAction('retrySync', 'recovery.actionStatus.sendRecord', { requiresSnapshot: true });

const createValidatePendingOrdersAction = (): RecoveryActionDescriptor =>
  createAction('validatePendingOrders', 'recovery.actions.validatePendingOrders.label');

const createRemoveInvalidOrdersAction = (): RecoveryActionDescriptor =>
  createAction('removeInvalidOrders', 'recovery.actionStatus.removeLabel', {
    requiresSnapshot: true,
    safetyLevel: 'destructive_local',
    confirmationRequired: true,
    confirmTitleKey: 'recovery.actionStatus.removeTitle',
    confirmMessageKey: 'recovery.actionStatus.removeMessage',
  });

const createRetryFinancialItemAction = (): RecoveryActionDescriptor =>
  createAction('retryFinancialItem', 'recovery.actions.retryFinancialItem.label', { requiresSnapshot: true });

const createRetryAllFailedFinancialAction = (): RecoveryActionDescriptor =>
  createAction('retryAllFailedFinancial', 'recovery.actions.retryAllFailedFinancial.label');

const createOpenOrderPaymentFixAction = (
  blocker: UnsettledPaymentBlocker,
  method: 'cash' | 'card' | null,
): RecoveryActionDescriptor =>
  withRecipe(
    createAction(
      'openOrderPaymentFix',
      'recovery.actions.openOrderPaymentFix.label',
      {
        descriptionKey: 'recovery.actions.openOrderPaymentFix.description',
        recommended: true,
        routeTarget: {
          screen: 'orderPayment',
          orderId: blocker.orderId,
          orderNumber: blocker.orderNumber,
          params: {
            openPayment: true,
            reasonCode: blocker.reasonCode,
            paymentMethod: method ?? blocker.paymentMethod ?? null,
          },
        },
      },
    ),
    RECOVERY_RECIPES.checkoutPaymentOpenPayment,
  );

const createRepairWaitingParentPaymentsAction = (): RecoveryActionDescriptor =>
  createAction(
    'repairWaitingParentPayments',
    'recovery.actions.repairWaitingParentPayments.label',
  );

const createRepairWaitingParentAdjustmentsAction = (): RecoveryActionDescriptor =>
  createAction(
    'repairWaitingParentAdjustments',
    'recovery.actions.repairWaitingParentAdjustments.label',
  );

const createClearLegacyFinancialOrphanAction = (): RecoveryActionDescriptor =>
  createAction(
    'clearLegacyFinancialOrphan',
    'recovery.actions.clearLegacyFinancialOrphan.label',
    {
      safetyLevel: 'destructive_local',
      confirmationRequired: true,
      confirmTitleKey: 'recovery.actions.clearLegacyFinancialOrphan.confirmTitle',
      confirmMessageKey: 'recovery.actions.clearLegacyFinancialOrphan.confirmMessage',
      confirmCheckboxKey: 'recovery.actions.clearLegacyFinancialOrphan.confirmCheckbox',
    },
  );

const createClearAllLegacyFinancialOrphansAction = (): RecoveryActionDescriptor =>
  withRecipe(
    createAction(
      'clearAllLegacyFinancialOrphans',
      'recovery.actions.clearAllLegacyFinancialOrphans.label',
      {
        descriptionKey: 'recovery.actions.clearAllLegacyFinancialOrphans.description',
        recommended: true,
        safetyLevel: 'destructive_local',
        requiresSnapshot: true,
        confirmationRequired: true,
        confirmTitleKey: 'recovery.actions.clearAllLegacyFinancialOrphans.confirmTitle',
        confirmMessageKey: 'recovery.actions.clearAllLegacyFinancialOrphans.confirmMessage',
        confirmCheckboxKey: 'recovery.actions.clearAllLegacyFinancialOrphans.confirmCheckbox',
      },
    ),
    RECOVERY_RECIPES.legacyFinancialBulkClear,
  );

const createRequeueFailedFinancialShiftRowsAction = (): RecoveryActionDescriptor =>
  createAction(
    'requeueFailedFinancialShiftRows',
    'recovery.actions.requeueFailedFinancialShiftRows.label',
  );

const createRequeueFailedAdjustmentMissingEndpointRowsAction =
  (): RecoveryActionDescriptor =>
    createAction(
      'requeueFailedAdjustmentMissingEndpointRows',
      'recovery.actions.requeueFailedAdjustmentMissingEndpointRows.label',
    );

const createRequeueFailedAdjustmentLegacyValidationRowsAction =
  (): RecoveryActionDescriptor =>
    createAction(
      'requeueFailedAdjustmentLegacyValidationRows',
      'recovery.actionStatus.preparePaymentUpdates',
    );

const actionableSyncBacklogTotal = (
  syncBacklog: DiagnosticsSystemHealth['syncBacklog'] | undefined,
): number => {
  if (!syncBacklog) { return 0; }
  return Object.values(syncBacklog).reduce((sum, statuses) => {
    return (
      sum +
      Object.entries(statuses).reduce((inner, [status, count]) => {
        if (status === 'synced' || status === 'applied') {
          return inner;
        }
        return inner + Number(count || 0);
      }, 0)
    );
  }, 0);
};

const describeModule = (moduleType?: string | null) =>
  MODULE_LABELS[moduleType || ''] ?? moduleType ?? 'Unknown module';

const isGenericParityFailureReason = (value?: string | null): boolean => {
  const normalized = value?.trim().toLowerCase();
  // A partial cycle names no failed record. Prefer the precise rejection from the queue.
  return normalized === 'legacy sync force failed' || normalized === 'parity_sync_partial';
};

const isDependencyParityReason = (value?: string | null): boolean => {
  const normalized = value?.trim().toLowerCase();
  if (!normalized) {
    return false;
  }

  return (
    normalized.includes('waiting for parent order sync') ||
    normalized.includes('waiting for parent payment sync') ||
    normalized.includes('waiting for parent') ||
    normalized.includes('parent order sync failed')
  );
};

const scoreParityItemReason = (item: SyncQueueItem): number => {
  const reason = item.errorMessage?.trim();
  if (!reason) {
    return -1;
  }

  if (item.status === 'failed' || item.status === 'conflict') {
    return 4;
  }

  if (!isDependencyParityReason(reason)) {
    return 3;
  }

  return 1;
};

export const getRepresentativeParityFailureReason = (
  lastParitySync?: DiagnosticsLastParitySync | null,
  parityItems: SyncQueueItem[] = [],
): string | null => {
  const parityItemReason =
    parityItems
      .filter((item) => typeof item.errorMessage === 'string' && item.errorMessage.trim())
      .sort((left, right) => scoreParityItemReason(right) - scoreParityItemReason(left))[0]
      ?.errorMessage?.trim() ?? null;
  const lastCycleReason = lastParitySync?.error?.trim() || lastParitySync?.reason?.trim() || null;

  if (parityItemReason && (!lastCycleReason || isGenericParityFailureReason(lastCycleReason))) {
    return parityItemReason;
  }

  return lastCycleReason || parityItemReason;
};

const pushIssue = (issues: RecoveryIssue[], issue: RecoveryIssue | null) => {
  if (!issue) { return; }
  if (issues.some((existing) => existing.id === issue.id)) {
    return;
  }
  issues.push(issue);
};

const buildInvalidOrdersIssue = (
  systemHealth: DiagnosticsSystemHealth,
): RecoveryIssue | null => {
  const invalidOrders = systemHealth.invalidOrders?.details ?? [];
  if (invalidOrders.length === 0) {
    return null;
  }

  return {
    id: 'invalid-orders',
    code: 'invalid_orders_pending',
    severity: 'critical',
    status: 'blocking',
    entityType: 'order',
    entityId: 'invalid-orders',
    titleKey: 'recovery.issues.invalidOrders.title',
    summaryKey: 'recovery.issues.invalidOrders.summary',
    guidanceKey: 'recovery.issues.invalidOrders.guidance',
    actions: [
      createValidatePendingOrdersAction(),
      createRemoveInvalidOrdersAction(),
    ],
    params: {
      count: invalidOrders.length,
      invalidRows: invalidOrders.map((order) => [order.queue_id, order.order_id]),
    },
  };
};

const buildSyncBlockerIssues = (
  systemHealth: DiagnosticsSystemHealth,
): DesktopRecoveryIssue[] => {
  return (systemHealth.syncBlockerDetails ?? []).flatMap((blocker): DesktopRecoveryIssue[] => {
    const owner = blocker.queue ?? (blocker.queueItemId ? 'parity_sync_queue' : 'sync_queue');
    const rowId = owner === 'parity_sync_queue' ? blocker.queueItemId : blocker.queueId;
    if (rowId == null) return [];
    const businessEventKey = `${owner}:${rowId}`;
    const id = `sync-blocker-${businessEventKey}`;
    const heldZNames = unitShiftsQueueReasonNames(blocker.blockerReason)
      ?? unitShiftsQueueReasonNames(blocker.lastError);
    const target = {
      queueOwner: owner,
      sampleItemId: owner === 'parity_sync_queue' ? rowId : null,
      queueStatus: blocker.queueStatus,
    };
    if (heldZNames !== null) {
      const issue = zReportHeldForPhoneShiftsIssue(id, heldZNames, blocker.entityId);
      return [{
        ...issue, businessEventKey, queueId: blocker.queueId,
        params: { ...issue.params, ...target },
        actions: [createContactDevAction()],
      }];
    }
    const retry = blocker.queueStatus === 'failed' &&
      !/UNKNOWN_CONFLICT_REVIEW/i.test(blocker.blockerReason ?? '')
      ? owner === 'parity_sync_queue' ? createRetryParityItemAction()
        : ['order', 'z_report'].includes(blocker.entityType) ? createRetrySyncAction()
        : null
      : null;
    return [{
      id, businessEventKey, code: blocker.blockerReason || 'sync_blocker',
      severity: 'error', status: 'blocking', entityType: blocker.entityType, entityId: blocker.entityId,
      titleKey: 'recovery.actionStatus.recordTitle',
      summaryKey: 'recovery.actionStatus.recordSummary',
      guidanceKey: 'recovery.actionStatus.recordGuidance',
      actions: [...(retry ? [retry] : []), createContactDevAction()],
      params: { ...target, blockerReason: blocker.blockerReason, lastError: blocker.lastError, entityType: blocker.entityType },
      orderId: blocker.orderId ?? null, orderNumber: blocker.orderNumber ?? null,
      paymentId: blocker.paymentId ?? null, adjustmentId: blocker.adjustmentId ?? null,
      queueId: blocker.queueId,
    }];
  });
};

const buildMissingCredentialIssue = (
  systemHealth: DiagnosticsSystemHealth,
  lastParitySync?: DiagnosticsLastParitySync | null,
): RecoveryIssue | null => {
  const credentialState = lastParitySync?.credentialState ?? systemHealth.credentialState;
  if (!credentialState || (credentialState.hasAdminUrl && credentialState.hasApiKey)) {
    return null;
  }

  const missing: string[] = [];
  if (!credentialState.hasAdminUrl) {
    missing.push('Admin URL');
  }
  if (!credentialState.hasApiKey) {
    missing.push('POS API key');
  }

  return {
    id: 'parity-missing-credentials',
    code: 'parity_missing_credentials',
    severity: 'critical',
    status: 'blocking',
    entityType: 'parity',
    entityId: 'processor',
    titleKey: 'recovery.issues.parityMissingCredentials.title',
    summaryKey: 'recovery.issues.parityMissingCredentials.summary',
    guidanceKey: 'recovery.issues.parityMissingCredentials.guidance',
    actions: [createOpenConnectionSettingsAction()],
    params: {
      missingItems: missing.join(', '),
    },
  };
};

const preferredCheckoutBlockerMethod = (
  blocker: UnsettledPaymentBlocker,
): 'cash' | 'card' | null => {
  if (
    blocker.reasonCode === 'missing_cash_payment' ||
    blocker.reasonCode === 'partial_cash_payment' ||
    blocker.paymentMethod === 'cash'
  ) {
    return 'cash';
  }

  if (
    blocker.reasonCode === 'missing_card_payment' ||
    blocker.reasonCode === 'partial_card_payment' ||
    blocker.paymentMethod === 'card'
  ) {
    return 'card';
  }

  return null;
};

/// field incident: a manager parked a frozen checkout so the till could
/// take orders again. Nothing was recorded for it: each one is checked against
/// the bank POS (or TWINT app) for its amount and time, and money already
/// taken is settled by a manager, never charged again.
const buildParkedCheckoutIssues = (systemHealth: DiagnosticsSystemHealth): RecoveryIssue[] =>
  (systemHealth.parkedCheckouts?.details ?? []).map((parked) => ({
    id: `checkout-parked-${parked.generation}`,
    code: 'checkout_parked',
    severity: 'warning',
    status: 'blocking',
    entityType: 'checkout',
    entityId: String(parked.generation),
    titleKey: 'recovery.issues.checkoutParked.title',
    summaryKey: 'recovery.issues.checkoutParked.summary',
    guidanceKey: 'recovery.issues.checkoutParked.guidance',
    actions: [],
    params: {
      amount: parked.amount === null ? '' : Number(parked.amount).toFixed(2),
      currency: parked.currency ?? '',
      method: parked.method ?? '',
      time: Number.isNaN(Date.parse(parked.parkedAt)) ? parked.parkedAt
        : new Date(parked.parkedAt).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' }),
      parkedAt: parked.parkedAt,
      outcome: parked.outcome,
    },
  }));

const buildCheckoutPaymentBlockerIssues = (
  systemHealth: DiagnosticsSystemHealth,
  localize?: PaymentBlockerLocalizer,
): RecoveryIssue[] => {
  const blockerSnapshot = systemHealth.checkoutPaymentBlockers;
  const blockers = blockerSnapshot?.details ?? [];
  if (blockers.length === 0) {
    return [];
  }

  return blockers.map((blocker) => {
    const preferredMethod = preferredCheckoutBlockerMethod(blocker);
    const outstandingAmount = Math.max(
      Number(blocker.totalAmount || 0) - Number(blocker.settledAmount || 0),
      0,
    );
    const localized = localize?.(blocker);
    // `platform_settlement_missing` means the money is with the platform and
    // the canonical settlement row was never written. Sending the operator to
    // the payment screen is a dead end — that screen REFUSES cash and card on
    // a platform-held order, by design. The money is not collected there; it
    // is recorded from the platform's own disposition.
    const settlementMissing = blocker.reasonCode === 'platform_settlement_missing';
    // The other half of the same break: the platform holds the money AND a
    // till row was recorded against it. Voiding that row alone lands on
    // `platform_settlement_missing` above, so the correction is one action:
    // void, then record the settlement the platform owes.
    const platformHoldsButTillWasCharged =
      blocker.reasonCode === 'platform_settlement_mismatch' &&
      blocker.reasonVariant === 'platform_holds';
    // Shared rule R4 (round 3): money the platform holds is restored from the
    // server, never collected at the till; the payment screen is never offered.
    const platformHeldRestoreOnly =
      blocker.platformHeld === true && !settlementMissing && !platformHoldsButTillWasCharged;
    const issue = {
      id: `checkout-payment-blocker-${blocker.orderId}`,
      code: blocker.reasonCode,
      severity: 'error',
      status: 'blocking',
      entityType: 'order',
      entityId: blocker.orderId,
      titleKey: 'recovery.issues.checkoutPaymentBlocker.title',
      summaryKey: 'recovery.issues.checkoutPaymentBlocker.summary',
      guidanceKey: 'recovery.issues.checkoutPaymentBlocker.guidance',
      actions: settlementMissing
        ? [
            createSettlePlatformOrderAction(blocker),
            createContactDevAction(),
          ]
        : platformHoldsButTillWasCharged
          ? [
              createRepairPlatformHeldDrawerRowAction(blocker),
              createContactDevAction(),
            ]
          : platformHeldRestoreOnly
            ? [createContactDevAction()]
            : [
                createOpenOrderPaymentFixAction(blocker, preferredMethod),
                createContactDevAction(),
              ],
      params: {
        orderNumber: blocker.orderNumber,
        reasonCode: blocker.reasonCode,
        reasonText: localized?.reason ?? blocker.reasonText,
        suggestedFix: localized?.fix ?? blocker.suggestedFix,
        paymentMethod: blocker.paymentMethod,
        paymentStatus: blocker.paymentStatus,
        totalAmount: Number(blocker.totalAmount || 0).toFixed(2),
        settledAmount: Number(blocker.settledAmount || 0).toFixed(2),
        outstandingAmount: outstandingAmount.toFixed(2),
        preferredMethod,
        sourceWindow: blockerSnapshot?.sourceWindow ?? 'active_shift',
      },
      orderId: blocker.orderId,
      orderNumber: blocker.orderNumber,
    } satisfies RecoveryIssue;
    if (platformHeldRestoreOnly) {
      return issue;
    }
    return withKnownSolution(
      issue,
      settlementMissing
        ? RECOVERY_RECIPES.platformSettlementSettle
        : platformHoldsButTillWasCharged
          ? RECOVERY_RECIPES.platformHeldDrawerRowRepair
          : RECOVERY_RECIPES.checkoutPaymentOpenPayment,
    );
  });
};

const buildParityProcessorIssue = (
  systemHealth: DiagnosticsSystemHealth,
  parityItems: SyncQueueItem[],
  lastParitySync?: DiagnosticsLastParitySync | null,
): RecoveryIssue | null => {
  const parityQueueStatus = systemHealth.parityQueueStatus;
  const total = parityQueueStatus?.total ?? 0;
  if (total <= 0) {
    return null;
  }

  const zeroProgress =
    lastParitySync?.status === 'completed' &&
    (lastParitySync.processed ?? 0) === 0 &&
    (lastParitySync.remaining ?? 0) > 0;

  const hasBlockedParityItems = parityItems.some((item) => {
    if (item.status === 'failed' || item.status === 'conflict' || item.status === 'processing') {
      return true;
    }

    return !item.nextRetryAt && typeof item.errorMessage === 'string' && item.errorMessage.trim().length > 0;
  });

  if ((!zeroProgress || !hasBlockedParityItems) && lastParitySync?.status !== 'failed') {
    return null;
  }

  const representativeReason = getRepresentativeParityFailureReason(lastParitySync, parityItems);
  const queueRowIds = parityItems.filter(item => item.status === 'pending' || item.status === 'processing')
    .slice(0, 50).map(item => item.id);
  const effectiveReason = representativeReason ?? 'Unknown parity failure';

  return {
    id: 'parity-processor-stalled',
    code: 'parity_processor_stalled_zero_progress',
    severity: 'error',
    status: 'blocking',
    entityType: 'parity',
    entityId: 'processor',
    titleKey: 'recovery.issues.parityProcessorStalled.title',
    summaryKey: 'recovery.issues.parityProcessorStalled.summary',
    guidanceKey: 'recovery.issues.parityProcessorStalled.guidance',
    actions: queueRowIds.length === 0
      ? [createContactDevAction()]
      : [createRunParitySyncAction(), createContactDevAction()],
    params: {
      queueRowIds,
      processed: lastParitySync?.processed ?? 0,
      remaining: lastParitySync?.remaining ?? total,
      failed: parityQueueStatus?.failed ?? 0,
      pending: parityQueueStatus?.pending ?? 0,
      finishedAt: lastParitySync?.finishedAt ?? null,
      reason: effectiveReason,
    },
  };
};

const parseJsonPayload = (raw?: string | null): Record<string, unknown> => {
  if (!raw) {
    return {};
  }
  try {
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed)
      ? parsed as Record<string, unknown>
      : {};
  } catch {
    return {};
  }
};

const payloadString = (
  payload: Record<string, unknown>,
  keys: string[],
): string | null => {
  for (const key of keys) {
    const value = payload[key];
    if (typeof value === 'string' && value.trim()) {
      return value.trim();
    }
  }
  return null;
};

const payloadNumber = (
  payload: Record<string, unknown>,
  keys: string[],
): number | null => {
  for (const key of keys) {
    const value = payload[key];
    if (typeof value === 'number' && Number.isFinite(value)) {
      return value;
    }
    if (typeof value === 'string' && value.trim()) {
      const parsed = Number(value);
      if (Number.isFinite(parsed)) {
        return parsed;
      }
    }
  }
  return null;
};

const isPaymentTotalConflictMessage = (message?: string | null): boolean => {
  const normalized = message?.toLowerCase() ?? '';
  return normalized.includes('payment exceeds order total') ||
    (normalized.includes('http 422') && normalized.includes('existing completed'));
};

const isInvalidDriverOrderPatchFailure = (item: SyncQueueItem): boolean => {
  if (item.tableName !== 'orders' || item.operation !== 'UPDATE') {
    return false;
  }
  if (item.status !== 'failed' && item.status !== 'conflict') {
    return false;
  }
  const normalized = item.errorMessage?.toLowerCase() ?? '';
  return normalized.includes('invalid driver');
};

const isOrderUpdateReplayBlocker = (item: SyncQueueItem): boolean => {
  if (item.tableName !== 'orders' || item.operation !== 'UPDATE') {
    return false;
  }
  if (!['pending', 'failed', 'conflict', 'processing'].includes(item.status)) {
    return false;
  }
  const normalized = item.errorMessage?.toLowerCase() ?? '';
  return normalized.includes('failed to update order') ||
    normalized.includes('menu_item_id') ||
    normalized.includes('order_items');
};

const isPaymentWaitingForParentOrderUpdate = (item: SyncQueueItem): boolean => {
  if (item.tableName !== 'payments') {
    return false;
  }
  const normalized = item.errorMessage?.toLowerCase() ?? '';
  return normalized.includes('waiting for parent order update sync') ||
    normalized.includes('order update not yet synced');
};

const isOrderUpdateWaitingForParentOrderSync = (item: SyncQueueItem): boolean => {
  if (item.tableName !== 'orders' || item.operation?.toUpperCase() !== 'UPDATE') {
    return false;
  }
  if (!['pending', 'failed', 'conflict', 'processing'].includes(item.status)) {
    return false;
  }
  const normalized = item.errorMessage?.toLowerCase() ?? '';
  return normalized.includes('waiting for parent order sync') ||
    normalized.includes('stale order update replay') ||
    normalized.includes('local parent order missing');
};

const isStaleOrderUpdateParentWait = (item: SyncQueueItem): boolean => {
  const normalized = item.errorMessage?.toLowerCase() ?? '';
  return normalized.includes('stale order update replay') ||
    normalized.includes('local parent order missing') ||
    (normalized.includes('deferred too many times') &&
      normalized.includes('waiting for parent order sync'));
};

const hasPendingParentOrderInsert = (
  parityItems: SyncQueueItem[],
  recordId: string,
): boolean =>
  parityItems.some((item) =>
    item.tableName === 'orders' &&
    item.operation?.toUpperCase() === 'INSERT' &&
    item.recordId === recordId &&
    ['pending', 'processing'].includes(item.status) &&
    !item.errorMessage,
  );

const extractPaymentTotalConflictMetric = (
  message: string,
  label: string,
): number | null => {
  const normalized = message.toLowerCase();
  const needle = label.toLowerCase();
  const start = normalized.indexOf(needle);
  if (start < 0) {
    return null;
  }
  const tail = message.slice(start + label.length).trimStart();
  const match = tail.match(/^-?\d+(?:\.\d+)?/);
  if (!match) {
    return null;
  }
  const parsed = Number(match[0]);
  return Number.isFinite(parsed) ? parsed : null;
};

const formatAmountParam = (value: number | null): string | null =>
  value === null ? null : value.toFixed(2);

const payloadArray = (
  payload: Record<string, unknown>,
  keys: string[],
): Record<string, unknown>[] => {
  for (const key of keys) {
    const value = payload[key];
    if (Array.isArray(value)) {
      return value.filter(
        (row): row is Record<string, unknown> =>
          !!row && typeof row === 'object' && !Array.isArray(row),
      );
    }
  }
  return [];
};

const settlementRefundTotalFromPayload = (payload: Record<string, unknown>): number | null => {
  const rows = payloadArray(payload, ['settlement_adjustments', 'settlementAdjustments']);
  if (rows.length === 0) {
    return null;
  }
  const refundTotal = rows.reduce((sum, row) => {
    const cents = payloadNumber(row, ['amount_cents', 'amountCents']);
    if (cents !== null) {
      return sum + cents / 100;
    }
    return sum + (payloadNumber(row, ['amount']) ?? 0);
  }, 0);
  return Number.isFinite(refundTotal) && refundTotal > 0 ? refundTotal : null;
};

const formatSettlementMath = (
  paymentAmount: string | null,
  settlementRefundTotal: number | null,
): string | null => {
  if (!paymentAmount || settlementRefundTotal === null) {
    return null;
  }
  const gross = Number(paymentAmount);
  if (!Number.isFinite(gross)) {
    return null;
  }
  const net = gross - settlementRefundTotal;
  return `${gross.toFixed(2)} - ${settlementRefundTotal.toFixed(2)} = ${net.toFixed(2)}`;
};

const buildPaymentTotalConflictIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const issues: RecoveryIssue[] = [];
  const suppressedRows = new Set<string>();

  for (const item of parityItems) {
    if (item.tableName !== 'payments' || !isPaymentTotalConflictMessage(item.errorMessage)) {
      continue;
    }

    const payload = parseJsonPayload(item.data);
    const error = item.errorMessage ?? '';
    const paymentId =
      payloadString(payload, ['paymentId', 'payment_id', 'local_payment_id']) ||
      item.recordId;
    const orderId =
      payloadString(payload, ['orderId', 'order_id', 'localOrderId', 'clientOrderId']) ||
      null;
    const remotePaymentId =
      payloadString(payload, ['remote_payment_id', 'canonical_payment_id']) || null;
    const localOrderTotal = formatAmountParam(
      payloadNumber(payload, ['orderTotal', 'order_total', 'totalAmount', 'total_amount']),
    );
    const remoteOrderTotal = formatAmountParam(
      extractPaymentTotalConflictMetric(error, 'order total:'),
    );
    const existingCompleted = formatAmountParam(
      extractPaymentTotalConflictMetric(error, 'existing completed:'),
    );
    const paymentAmount = formatAmountParam(
      extractPaymentTotalConflictMetric(error, 'payment:') ??
        payloadNumber(payload, ['amount', 'paymentAmount']),
    );
    const settlementRefundTotal = settlementRefundTotalFromPayload(payload);
    const settlementMath = formatSettlementMath(paymentAmount, settlementRefundTotal);

    suppressedRows.add(`${item.tableName}:${item.recordId}`);
    issues.push(withKnownSolution({
      id: `payment-total-conflict-${item.id}`,
      code: 'payment_total_conflict',
      severity: 'error',
      status: 'blocking',
      entityType: 'payment',
      entityId: paymentId,
      titleKey: 'recovery.issues.paymentTotalConflict.title',
      summaryKey: 'recovery.issues.paymentTotalConflict.summary',
      guidanceKey: 'recovery.issues.paymentTotalConflict.guidance',
      actions: [
        createRepairPaymentTotalConflictAction(),
        createRetryParityItemAction(),
        createRunParitySyncAction(),
      ],
      params: {
        sampleItemId: item.id,
        sampleTableName: item.tableName,
        sampleRecordId: item.recordId,
        moduleType: item.moduleType || 'payment',
        lastError: item.errorMessage ?? null,
        paymentId,
        orderId,
        remotePaymentId,
        localOrderTotal,
        remoteOrderTotal,
        orderTotal: remoteOrderTotal,
        paymentAmount,
        existingCompleted,
        settlementMath,
        settlementRefundTotal: formatAmountParam(settlementRefundTotal),
      },
      orderId,
      paymentId,
    }, RECOVERY_RECIPES.paymentTotalConflictRepair));
  }

  return { issues, suppressedRows };
};

const buildInvalidDriverOrderIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isInvalidDriverOrderPatchFailure);
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }

  const sample = rows[0];
  const payload = parseJsonPayload(sample.data);
  const driverId = payloadString(payload, ['driverId', 'driver_id']);
  const driverName = payloadString(payload, ['driverName', 'driver_name']);
  const orderId = payloadString(payload, ['orderId', 'order_id']) || sample.recordId;
  const suppressedRows = new Set(rows.map((item) => `${item.tableName}:${item.recordId}`));

  return {
    suppressedRows,
    issues: [
      {
        id: `order-invalid-driver-${sample.id}`,
        code: 'order_invalid_driver_update',
        severity: 'error',
        status: 'blocking',
        entityType: 'order',
        entityId: orderId,
        titleKey: 'recovery.issues.orderInvalidDriverUpdate.title',
        summaryKey: 'recovery.issues.orderInvalidDriverUpdate.summary',
        guidanceKey: 'recovery.issues.orderInvalidDriverUpdate.guidance',
        actions: [
          createRepairInvalidDriverOrderUpdateAction(),
          createRetryParityItemAction(),
          createRunParitySyncAction(),
        ],
        params: {
          count: rows.length,
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          moduleType: sample.moduleType || 'orders',
          sampleError: sample.errorMessage ?? null,
          lastError: sample.errorMessage ?? null,
          orderId,
          driverId,
          driverName,
        },
        orderId,
      },
    ],
  };
};

const buildOrderUpdateParentWaitIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems
    .filter(isOrderUpdateWaitingForParentOrderSync)
    .filter((item) => !hasPendingParentOrderInsert(parityItems, item.recordId));
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }

  const sample = rows[0];
  const payload = parseJsonPayload(sample.data);
  const orderId = payloadString(payload, ['orderId', 'order_id']) || sample.recordId;
  const orderNumber = payloadString(payload, ['orderNumber', 'order_number']);
  const totalAmount = formatAmountParam(
    payloadNumber(payload, ['totalAmount', 'total_amount']),
  );
  const suppressedRows = new Set(rows.map((item) => `${item.tableName}:${item.recordId}`));
  const stale = rows.some(isStaleOrderUpdateParentWait);

  const issue = withKnownSolution({
    id: `order-update-parent-wait-${sample.id}`,
    code: stale ? 'stale_order_update_parent_wait' : 'order_update_parent_wait',
    severity: stale ? 'error' : 'warning',
    status: 'blocking',
    entityType: 'order',
    entityId: orderId,
    titleKey: stale
      ? 'recovery.issues.staleOrderUpdateParentWait.title'
      : 'recovery.issues.orderUpdateParentWait.title',
    summaryKey: stale
      ? 'recovery.issues.staleOrderUpdateParentWait.summary'
      : 'recovery.issues.orderUpdateParentWait.summary',
    guidanceKey: stale
      ? 'recovery.issues.staleOrderUpdateParentWait.guidance'
      : 'recovery.issues.orderUpdateParentWait.guidance',
    actions: [
      createRepairOrderUpdateReplayBlockersAction(),
      createRetryParityModuleAction(),
      createRetryParityItemAction(),
      createRunParitySyncAction(),
    ],
    params: {
      count: rows.length,
      sampleItemId: sample.id,
      sampleTableName: sample.tableName,
      sampleRecordId: sample.recordId,
      sampleError: sample.errorMessage ?? null,
      lastError: sample.errorMessage ?? null,
      moduleType: sample.moduleType || 'orders',
      orderId,
      orderNumber,
      totalAmount,
    },
    orderId,
    orderNumber,
  }, RECOVERY_RECIPES.orderUpdateReplayRepair);

  return {
    suppressedRows,
    issues: [issue],
  };
};

const buildOrderUpdateReplayBlockerIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isOrderUpdateReplayBlocker);
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }

  const dependentPayments = parityItems.filter(isPaymentWaitingForParentOrderUpdate);
  const sample = rows[0];
  const payload = parseJsonPayload(sample.data);
  const orderId = payloadString(payload, ['orderId', 'order_id']) || sample.recordId;
  const orderNumber = payloadString(payload, ['orderNumber', 'order_number']);
  const suppressedRows = new Set([
    ...rows.map((item) => `${item.tableName}:${item.recordId}`),
    ...dependentPayments.map((item) => `${item.tableName}:${item.recordId}`),
  ]);

  return {
    suppressedRows,
    issues: [
      {
        id: `order-update-replay-blocked-${sample.id}`,
        code: 'order_update_replay_blocked',
        severity: 'error',
        status: 'blocking',
        entityType: 'order',
        entityId: orderId,
        titleKey: 'recovery.issues.orderUpdateReplayBlocked.title',
        summaryKey: 'recovery.issues.orderUpdateReplayBlocked.summary',
        guidanceKey: 'recovery.issues.orderUpdateReplayBlocked.guidance',
        actions: [
          createRepairOrderUpdateReplayBlockersAction(),
          createRetryParityModuleAction(),
          createRunParitySyncAction(),
        ],
        params: {
          count: rows.length,
          dependentPaymentCount: dependentPayments.length,
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          sampleError: sample.errorMessage ?? null,
          lastError: sample.errorMessage ?? null,
          moduleType: sample.moduleType || 'orders',
          orderId,
          orderNumber,
        },
        orderId,
        orderNumber,
      },
    ],
  };
};

const isCatalogAvailabilityPatchFailure = (item: SyncQueueItem): boolean => {
  if (item.status !== 'failed') {
    return false;
  }
  if (!['menu_categories', 'subcategories', 'menu_subcategories'].includes(item.tableName)) {
    return false;
  }
  const normalized = item.errorMessage?.toLowerCase() ?? '';
  return normalized.includes('generic pos sync updates are not allowed') ||
    normalized.includes('http 405');
};

const buildCatalogAvailabilityIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isCatalogAvailabilityPatchFailure);
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }

  const sample = rows[0];
  const suppressedRows = new Set(rows.map((item) => `${item.tableName}:${item.recordId}`));
  return {
    suppressedRows,
    issues: [
      {
        id: `catalog-availability-retry-${sample.id}`,
        code: 'catalog_availability_retry',
        severity: 'error',
        status: 'blocking',
        entityType: 'catalog',
        entityId: sample.recordId,
        titleKey: 'recovery.issues.catalogAvailabilityRetry.title',
        summaryKey: 'recovery.issues.catalogAvailabilityRetry.summary',
        guidanceKey: 'recovery.issues.catalogAvailabilityRetry.guidance',
        actions: [
          createRetryCatalogAvailabilityAction(),
          createRetryParityModuleAction(),
          createRunParitySyncAction(),
        ],
        params: {
          count: rows.length,
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          sampleError: sample.errorMessage ?? null,
          moduleType: sample.moduleType || 'catalog',
        },
      },
    ],
  };
};

/// Customer-directory rows: `customers` and `customer_addresses` of module
/// `customers`, exactly the rows the native closeout drain leaves out of the Z
/// gate (`sync_queue::is_closeout_exempt_row`).
///
/// Incident 2026-09-28 (field incident, desktop 1.4.118): symptom — «Cannot close
/// day: pre-Z-report sync failed: PARITY_SYNC_PARTIAL» while Sync health
/// showed a red «some updates could not be sent» card offering only retry.
/// Root cause — the office refused a customer's 11-digit phone
/// (400 INVALID_PHONE), the till queued the customer anyway, and any failed
/// parity row blocked the Z. A Z never reads the customer directory (orders
/// carry the customer's name and phone), so these rows no longer block the
/// day close; they stay visible here as a non-blocking card that says so and
/// names the office's reason. Regression: tests/services/
/// sync-recovery-issues.test.ts «a customer the office refused ...».
///
/// Release gate: this card is only true together with the native closeout
/// exemption (`force_sync_until_closeout_stable` with its CloseoutBlocking
/// scope; Rust tests `sync::tests::closeout_drain_*`) and the coded
/// create/update rejections of the native customer commands. They ship in the
/// same desktop build as this renderer; never release this builder on a
/// native side that still lets a customers row block the Z, or the card would
/// tell the cashier the day can be closed when it cannot.
const isCustomerDirectoryRow = (item: SyncQueueItem): boolean =>
  (item.tableName === 'customers' || item.tableName === 'customer_addresses') &&
  (item.moduleType ?? '') === 'customers';

/// Customer-directory cards never block the day close. `recovering` is the
/// only non-blocking status the recovery contract has; `closeoutBlocking:
/// false` in the params says why the card is not in the blocking list.
const CUSTOMER_DIRECTORY_ISSUE_STATUS = 'recovering' as const;

const CUSTOMER_ADDRESS_DEFAULT_CONFLICT_MARKER = 'CUSTOMER_ADDRESS_DEFAULT_CONFLICT';
const CUSTOMER_ADDRESS_DEFAULT_RETRY_MARKER = 'CUSTOMER_ADDRESS_DEFAULT_RETRY';
const CUSTOMER_ADDRESS_DEFAULT_LEGACY_INDEX_SIGNATURE =
  'idx_customer_addresses_default_unique';

const isCustomerAddressDefaultFailure = (item: SyncQueueItem): boolean => {
  if (item.tableName !== 'customer_addresses' || item.moduleType !== 'customers' ||
      (item.operation !== 'INSERT' && item.operation !== 'UPDATE')) {
    return false;
  }
  if (item.status !== 'failed' && item.status !== 'conflict') {
    return false;
  }
  const message = item.errorMessage ?? '';
  if (/unauthori[sz]ed|forbidden|privacy|permission denied|row.level security/i.test(message)) {
    return false;
  }
  return new RegExp(
    `(?:^|[^A-Za-z0-9_])(?:${CUSTOMER_ADDRESS_DEFAULT_CONFLICT_MARKER}|${CUSTOMER_ADDRESS_DEFAULT_RETRY_MARKER}|${CUSTOMER_ADDRESS_DEFAULT_LEGACY_INDEX_SIGNATURE})(?:$|[^A-Za-z0-9_])`,
  ).test(message);
};

const customerAddressDefaultMatchedSignal = (
  message?: string | null,
): 'unique_default_conflict' | 'lock_contention' | 'legacy_index_conflict' => {
  const value = message ?? '';
  if (value.includes(CUSTOMER_ADDRESS_DEFAULT_RETRY_MARKER)) {
    return 'lock_contention';
  }
  if (value.includes(CUSTOMER_ADDRESS_DEFAULT_CONFLICT_MARKER)) {
    return 'unique_default_conflict';
  }
  return 'legacy_index_conflict';
};

const buildCustomerAddressDefaultConflictIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isCustomerAddressDefaultFailure);
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }

  const sample = rows[0];
  const suppressedRows = new Set(rows
    .filter(item => parityItems.filter(other => other.tableName === item.tableName && other.recordId === item.recordId).every(isCustomerAddressDefaultFailure))
    .map((item) => `${item.tableName}:${item.recordId}`));

  const issue = withKnownSolution(
    {
      id: `customer-address-default-conflict-${sample.id}`,
      code: 'customer_address_default_conflict',
      severity: 'error',
      // A customer-directory row: it never blocks the day close.
      status: CUSTOMER_DIRECTORY_ISSUE_STATUS,
      entityType: 'customer_address',
      entityId: sample.recordId,
      titleKey: 'recovery.issues.customerAddressDefaultConflict.title',
      summaryKey: 'recovery.issues.customerAddressDefaultConflict.summary',
      guidanceKey: 'recovery.issues.customerAddressDefaultConflict.guidance',
      actions: [
        createRetryCustomerAddressDefaultAction(),
        createContactDevAction(),
      ],
      params: {
        count: rows.length,
        sampleItemId: sample.id,
        sampleTableName: sample.tableName,
        sampleRecordId: sample.recordId,
        moduleType: sample.moduleType || 'customers',
        matchedSignal: customerAddressDefaultMatchedSignal(sample.errorMessage),
        lastError: sample.errorMessage ?? null,
        closeoutBlocking: false,
      },
    } satisfies RecoveryIssue,
    RECOVERY_RECIPES.customerAddressDefaultConflictRepair,
  );

  return { suppressedRows, issues: [issue] };
};

/// The native replay stores a non-retriable 4xx on a customer-directory row
/// as `HTTP_{status}_CLIENT_ERROR`, followed by `:{CODE}` when the office
/// named a bounded machine code (`HTTP_400_CLIENT_ERROR:INVALID_PHONE`).
/// Rows from older builds carry the bare form.
const CUSTOMER_CLIENT_ERROR_PATTERN =
  /(?:^|[^A-Za-z0-9_])HTTP_(\d{3})_CLIENT_ERROR(?::([A-Z0-9_]{1,64}))?(?![A-Za-z0-9_])/;

const CUSTOMER_PHONE_REJECTION_CODES = new Set(['INVALID_PHONE', 'COUNTRY_CONTEXT_REQUIRED']);

const readCustomerClientError = (
  message?: string | null,
): { status: number; code: string | null } | null => {
  const match = CUSTOMER_CLIENT_ERROR_PATTERN.exec(message ?? '');
  return match ? { status: Number(match[1]), code: match[2] ?? null } : null;
};

const isCustomerPhoneRejection = (item: SyncQueueItem): boolean => {
  const rejection = readCustomerClientError(item.errorMessage);
  return Boolean(rejection?.code && CUSTOMER_PHONE_REJECTION_CODES.has(rejection.code));
};

const buildCustomerDirectoryFailureIssues = (
  parityItems: SyncQueueItem[],
  alreadyCovered: Set<string>,
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(
    (item) =>
      isCustomerDirectoryRow(item) &&
      (item.status === 'failed' || item.status === 'conflict') &&
      !alreadyCovered.has(`${item.tableName}:${item.recordId}`),
  );
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }

  const phoneRows = rows.filter(isCustomerPhoneRejection);
  const phoneRejected = phoneRows.length > 0;
  const sample = phoneRows[0] ?? rows[0];
  const rejection = readCustomerClientError(sample.errorMessage);
  const issueKey = phoneRejected ? 'customerPhoneRejected' : 'customerDirectoryNotSynced';

  return {
    suppressedRows: new Set(rows.map((item) => `${item.tableName}:${item.recordId}`)),
    issues: [
      {
        id: phoneRejected ? 'customer-phone-rejected' : 'customer-directory-not-synced',
        code: phoneRejected ? 'customer_phone_rejected' : 'customer_directory_not_synced',
        severity: 'warning',
        status: CUSTOMER_DIRECTORY_ISSUE_STATUS,
        entityType: sample.tableName === 'customer_addresses' ? 'customer_address' : 'customer',
        entityId: sample.recordId,
        titleKey: `recovery.issues.${issueKey}.title`,
        summaryKey: `recovery.issues.${issueKey}.summary`,
        guidanceKey: `recovery.issues.${issueKey}.guidance`,
        actions: [createRetryParityItemAction(), createRetryParityModuleAction()],
        params: {
          count: rows.length,
          moduleType: 'customers',
          moduleLabel: describeModule('customers'),
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          sampleError: sample.errorMessage ?? null,
          rejectionStatus: rejection?.status ?? null,
          rejectionCode: rejection?.code ?? null,
          closeoutBlocking: false,
        },
      },
    ],
  };
};

/// Salon #95 (founder 29/11/2026, «Προειδοποίηση»): a booking made without a connection at a time outside the
/// staff schedule, refused when it was sent (`SERVER_CONFLICT_SCHEDULE_CONFIRMATION_REQUIRED: …`). It is never
/// dropped: Health names it in plain words and offers «Επιβεβαίωση και αποστολή» to the staff member on shift
/// (the #84 rule), which sends the same booking again with that confirmation.
const APPOINTMENT_SCHEDULE_CONFIRMATION_MARKER = 'SCHEDULE_CONFIRMATION_REQUIRED';

const isAppointmentScheduleConfirmationRow = (item: SyncQueueItem): boolean =>
  item.tableName === 'appointments' &&
  item.status === 'conflict' &&
  (item.errorMessage ?? '').includes(APPOINTMENT_SCHEDULE_CONFIRMATION_MARKER);

/** The booking's customer and time as the staff wrote them (a wall clock is shown as written). */
const appointmentQueueFacts = (item: SyncQueueItem): { customer: string; time: string } => {
  let data: Record<string, unknown> = {};
  try {
    const parsed = typeof item.data === 'string' ? JSON.parse(item.data) : item.data;
    if (parsed && typeof parsed === 'object') data = parsed as Record<string, unknown>;
  } catch { /* An unreadable payload is still named by the issue, without its facts. */ }
  const customer = typeof data.customer_name === 'string' ? data.customer_name.trim() : '';
  const start = typeof data.start_time === 'string' ? data.start_time : '';
  const wall = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}/.test(start) && !/[Zz]|[+-]\d{2}:\d{2}$/.test(start);
  const instant = start && !wall ? new Date(start) : null;
  const time = wall
    ? `${start.slice(8, 10)}/${start.slice(5, 7)} ${start.slice(11, 16)}`
    : instant && Number.isFinite(instant.getTime())
      ? `${String(instant.getDate()).padStart(2, '0')}/${String(instant.getMonth() + 1).padStart(2, '0')} ${String(instant.getHours()).padStart(2, '0')}:${String(instant.getMinutes()).padStart(2, '0')}`
      : '';
  return { customer, time };
};

const buildAppointmentScheduleConfirmationIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isAppointmentScheduleConfirmationRow);
  return {
    suppressedRows: new Set(rows.map((item) => `${item.tableName}:${item.recordId}`)),
    issues: rows.map((item) => {
      const facts = appointmentQueueFacts(item);
      return {
          id: `appointment-schedule-confirmation-${item.id}`,
          code: 'appointment_schedule_confirmation',
          severity: 'error',
          // The native Z gate exempts only the customer directory: a parked booking blocks the day close
          // (fail-closed) until it is sent, so the card says so.
          status: 'blocking',
          entityType: 'appointment',
          entityId: item.recordId,
          titleKey: 'recovery.issues.appointmentScheduleConfirmation.title',
          summaryKey: facts.customer && facts.time
            ? 'recovery.issues.appointmentScheduleConfirmation.summary'
            : 'recovery.issues.appointmentScheduleConfirmation.summaryUnnamed',
          guidanceKey: 'recovery.issues.appointmentScheduleConfirmation.guidance',
          actions: [createConfirmAppointmentScheduleAction(), createContactDevAction()],
          params: {
            customer: facts.customer,
            time: facts.time,
            sampleItemId: item.id,
            queueItemId: item.id,
            sampleTableName: item.tableName,
            sampleRecordId: item.recordId,
            moduleType: item.moduleType || 'appointments',
            closeoutBlocking: true,
          },
        } satisfies RecoveryIssue;
    }),
  };
};

const SERVER_CONFLICT_DUPLICATE_MARKER = 'SERVER_CONFLICT_DUPLICATE';

/// A customer INSERT the office rejected because it already holds the phone.
///
/// The office refuses to merge on the till's behalf — a terminal must not be
/// able to pull a stranger's record by guessing a number — so it answers
/// `DUPLICATE` and tells the operator to select the existing record
/// explicitly. A replay worker cannot do that, which is why «retry» kept
/// answering «Η ενέργεια απέτυχε» on a live shop for twenty hours while the
/// sync card stayed red.
const isDuplicateCustomerConflict = (item: SyncQueueItem): boolean =>
  item.tableName === 'customers' &&
  item.operation === 'INSERT' &&
  item.status === 'conflict' &&
  (item.errorMessage ?? '').includes(SERVER_CONFLICT_DUPLICATE_MARKER);

const buildDuplicateCustomerConflictIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isDuplicateCustomerConflict);
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }

  const suppressedRows = new Set(rows.map((item) => `${item.tableName}:${item.recordId}`));
  const sample = rows[0];

  const issue = withKnownSolution(
    {
      id: `duplicate-customer-conflict-${sample.id}`,
      code: 'duplicate_customer_conflict',
      severity: 'error',
      // A customer-directory row: it never blocks the day close, but only the
      // adoption below clears it.
      status: CUSTOMER_DIRECTORY_ISSUE_STATUS,
      entityType: 'customer',
      entityId: sample.recordId,
      titleKey: 'recovery.issues.duplicateCustomerConflict.title',
      summaryKey: 'recovery.issues.duplicateCustomerConflict.summary',
      guidanceKey: 'recovery.issues.duplicateCustomerConflict.guidance',
      actions: [createResolveDuplicateCustomerAction(), createContactDevAction()],
      params: {
        count: rows.length,
        sampleItemId: sample.id,
        queueItemId: sample.id,
        sampleTableName: sample.tableName,
        sampleRecordId: sample.recordId,
        moduleType: sample.moduleType || 'customers',
        lastError: sample.errorMessage ?? null,
        closeoutBlocking: false,
      },
    } satisfies RecoveryIssue,
    RECOVERY_RECIPES.duplicateCustomerConflictResolve,
  );

  return { suppressedRows, issues: [issue] };
};

/// A queued Z the server holds while phone shifts of the unit are open
/// (founder rule 13/10/2026). The native queue keeps it pending, stores the
/// code and the shifts' names, and sends it by itself once they close: the
/// operator reads which phone shifts to close, never the stored code
/// (review 14/10/2026).
const isZReportHeldForPhoneShiftsRow = (item: SyncQueueItem): boolean =>
  item.tableName === 'z_reports' && unitShiftsQueueReasonNames(item.errorMessage) !== null;

const zReportHeldForPhoneShiftsIssue = (
  id: string,
  names: string,
  entityId: string,
): RecoveryIssue => ({
  id,
  code: 'z_report_held_for_phone_shifts',
  severity: 'error',
  status: 'blocking',
  entityType: 'z_report',
  entityId,
  titleKey: 'recovery.issues.zReportHeldForPhoneShifts.title',
  summaryKey: names
    ? 'recovery.issues.zReportHeldForPhoneShifts.summary'
    : 'recovery.issues.zReportHeldForPhoneShifts.summaryUnnamed',
  guidanceKey: 'recovery.issues.zReportHeldForPhoneShifts.guidance',
  actions: [createContactDevAction()],
  params: { shifts: names },
});

const buildZReportHeldForPhoneShiftsIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isZReportHeldForPhoneShiftsRow);
  return {
    suppressedRows: new Set(rows.map((item) => `${item.tableName}:${item.recordId}`)),
    issues: rows.map((item) => zReportHeldForPhoneShiftsIssue(
      `z-report-held-for-phone-shifts-${item.id}`,
      unitShiftsQueueReasonNames(item.errorMessage) ?? '',
      item.recordId,
    )),
  };
};

/// The server's machine code for a money write against a shift whose figures
/// a remote close froze (the native replay stores the conflict as
/// `SERVER_CONFLICT_REMOTE_HANDOVER_SNAPSHOT_FROZEN: <sentence>`).
const REMOTE_HANDOVER_SNAPSHOT_FROZEN_MARKER = 'REMOTE_HANDOVER_SNAPSHOT_FROZEN';

const isRemoteHandoverFrozenRow = (item: SyncQueueItem): boolean =>
  (item.status === 'conflict' || item.status === 'failed') &&
  (item.errorMessage ?? '').includes(REMOTE_HANDOVER_SNAPSHOT_FROZEN_MARKER);

/// Money records the server refused because their shift was closed on another
/// device (06/10/2026). A retry never succeeds and the native replay never
/// retries them: the operator reads why in plain words and what a manager
/// does, instead of a raw conflict code.
const buildRemoteHandoverFrozenIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isRemoteHandoverFrozenRow);
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }
  const sample = rows[0];
  return {
    suppressedRows: new Set(rows.map((item) => `${item.tableName}:${item.recordId}`)),
    issues: [
      {
        id: `remote-handover-snapshot-frozen-${sample.id}`,
        code: 'remote_handover_snapshot_frozen',
        severity: 'error',
        status: 'blocking',
        entityType: 'parity_module',
        entityId: sample.moduleType || sample.tableName,
        titleKey: 'recovery.issues.remoteHandoverSnapshotFrozen.title',
        summaryKey: 'recovery.issues.remoteHandoverSnapshotFrozen.summary',
        guidanceKey: 'recovery.issues.remoteHandoverSnapshotFrozen.guidance',
        actions: [createContactDevAction()],
        params: {
          count: rows.length,
          moduleType: sample.moduleType || null,
          moduleLabel: describeModule(sample.moduleType || 'financial'),
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          sampleError: sample.errorMessage ?? null,
        },
      },
    ],
  };
};

/// A paid order edit that desktop 1.4.122 saved without its identity, which
/// the server then refused for good (a newer edit exists, or another terminal
/// owns the order). The native replay marks it `LEGACY_EDIT_REVIEW_REQUIRED`
/// and never sends it again (review 06/10/2026); nothing was collected twice.
/// The operator reads what happened and that a manager reviews the order,
/// instead of a raw English conflict.
const LEGACY_EDIT_REVIEW_MARKER = 'LEGACY_EDIT_REVIEW_REQUIRED';

const isLegacyEditReviewRow = (item: SyncQueueItem): boolean =>
  item.tableName === 'orders' &&
  (item.status === 'conflict' || item.status === 'failed') &&
  (item.errorMessage ?? '').startsWith(LEGACY_EDIT_REVIEW_MARKER);

const buildLegacyEditReviewIssues = (
  parityItems: SyncQueueItem[],
): { issues: RecoveryIssue[]; suppressedRows: Set<string> } => {
  const rows = parityItems.filter(isLegacyEditReviewRow);
  if (rows.length === 0) {
    return { issues: [], suppressedRows: new Set() };
  }
  const sample = rows[0];
  const payload = parseJsonPayload(sample.data);
  return {
    suppressedRows: new Set(rows.map((item) => `${item.tableName}:${item.recordId}`)),
    issues: [
      {
        id: `legacy-edit-review-${sample.id}`,
        code: 'legacy_edit_review_required',
        severity: 'error',
        status: 'blocking',
        entityType: 'order',
        entityId: sample.recordId,
        titleKey: 'recovery.issues.legacyEditReview.title',
        summaryKey: 'recovery.issues.legacyEditReview.summary',
        guidanceKey: 'recovery.issues.legacyEditReview.guidance',
        actions: [createContactDevAction()],
        params: {
          count: rows.length,
          orderId: payloadString(payload, ['orderId', 'order_id']) || sample.recordId,
          orderNumber: payloadString(payload, ['orderNumber', 'order_number']),
          moduleType: sample.moduleType || 'orders',
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          sampleError: sample.errorMessage ?? null,
        },
      },
    ],
  };
};

const buildParityModuleIssues = (
  parityItems: SyncQueueItem[],
  suppressedRows: Set<string>,
): RecoveryIssue[] => {
  if (parityItems.length === 0) {
    return [];
  }

  const grouped = new Map<
    string,
    { pending: SyncQueueItem[]; failed: SyncQueueItem[]; conflict: SyncQueueItem[] }
  >();
  for (const item of parityItems) {
    if (suppressedRows.has(`${item.tableName}:${item.recordId}`)) {
      continue;
    }
    const moduleType = item.moduleType || 'orders';
    const bucket = grouped.get(moduleType) ?? { pending: [], failed: [], conflict: [] };
    // A conflict used to land in `pending`, so a permanently blocked row was
    // shown as a backlog that was "still pending" and offered a retry that
    // could not touch it — the drain loop only claims pending rows. A live shop
    // sat on that card for twelve hours. A conflict is its own state: blocking,
    // and only clearable by acting on the row.
    if (item.status === 'conflict') {
      bucket.conflict.push(item);
    } else if (item.status === 'failed') {
      bucket.failed.push(item);
    } else {
      bucket.pending.push(item);
    }
    grouped.set(moduleType, bucket);
  }

  const issues: RecoveryIssue[] = [];
  for (const [moduleType, bucket] of grouped.entries()) {
    const moduleLabel = describeModule(moduleType);
    if (bucket.failed.length > 0) {
      const sample = bucket.failed[0];
      pushIssue(issues, {
        id: `parity-module-failed-${moduleType}`,
        code: 'parity_module_failed_items',
        severity: 'error',
        status: 'blocking',
        entityType: 'parity_module',
        entityId: moduleType,
        titleKey: 'recovery.issues.parityModuleFailed.title',
        summaryKey: 'recovery.issues.parityModuleFailed.summary',
        guidanceKey: 'recovery.issues.parityModuleFailed.guidance',
        actions: /UNKNOWN_CONFLICT_REVIEW/i.test(sample.errorMessage ?? '')
          ? [createContactDevAction()] : [createRetryParityItemAction(), createContactDevAction()],
        params: {
          moduleType,
          moduleLabel,
          count: bucket.failed.length,
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          sampleError: sample.errorMessage ?? null,
        },
      });
    }

    if (bucket.conflict.length > 0) {
      const sample = bucket.conflict[0];
      pushIssue(issues, {
        id: `parity-module-conflict-${moduleType}`,
        code: 'parity_module_conflict_items',
        severity: 'error',
        status: 'blocking',
        entityType: 'parity_module',
        entityId: moduleType,
        titleKey: 'recovery.issues.parityModuleConflict.title',
        summaryKey: 'recovery.issues.parityModuleConflict.summary',
        guidanceKey: 'recovery.issues.parityModuleConflict.guidance',
        actions: [createContactDevAction()],
        params: {
          moduleType,
          moduleLabel,
          count: bucket.conflict.length,
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          // The reason is the whole point of this card: the operator cannot act
          // on "blocked", only on why.
          sampleError: sample.errorMessage ?? null,
          conflictStrategy: sample.conflictStrategy ?? null,
        },
      });
    }

    if (bucket.pending.length > 0) {
      const sample = bucket.pending[0];
      pushIssue(issues, {
        id: `parity-module-pending-${moduleType}`,
        code: 'parity_module_pending_items',
        severity: 'warning',
        status: 'recovering',
        entityType: 'parity_module',
        entityId: moduleType,
        titleKey: 'recovery.issues.parityModulePending.title',
        summaryKey: 'recovery.issues.parityModulePending.summary',
        guidanceKey: 'recovery.issues.parityModulePending.guidance',
        actions: [createRunParitySyncAction()],
        params: {
          queueRowIds: bucket.pending.slice(0, 50).map(item => item.id),
          moduleType,
          moduleLabel,
          count: bucket.pending.length,
          sampleItemId: sample.id,
          sampleTableName: sample.tableName,
          sampleRecordId: sample.recordId,
          nextRetryAt: sample.nextRetryAt ?? null,
        },
      });
    }
  }

  return issues;
};

// A cash/card receipt is recorded before its parent order has necessarily
// reached the server. Keep its integrity record, but only alert the cashier
// for an actual fault or a wait that outlives the order-notice grace period.
const paymentOrderWaitUntil = (
  issue: SyncFinancialIntegrityIssue,
  parityItems: SyncQueueItem[],
  financialItems: SyncFinancialQueueItem[],
  health: DiagnosticsSystemHealth,
): number | undefined => {
  if (issue.syncState !== 'waiting_parent' || !issue.orderId || !issue.paymentId ||
      !['pending', 'queued', 'syncing', 'synced'].includes(issue.parentSyncState ?? '') ||
      (issue.queueStatus != null && !['pending', 'deferred', 'in_progress', 'queued_remote'].includes(issue.queueStatus))) return;
  const created = parseQueueTimestampMs(issue.createdAt);
  const now = Date.now();
  if (created == null || created > now) return;
  const until = created + WAITING_PARENT_BLOCKING_AGE_MS;
  if (until <= now) return;

  const reason = issue.lastError?.trim().toLowerCase() ?? '';
  const update = reason === 'waiting for parent order update sync' || reason === 'order update not yet synced';
  if (!update && (issue.parentHasRemoteIdentity !== false || issue.parentSyncState === 'synced' ||
      !['', 'waiting for parent order sync', 'order not yet synced'].includes(reason))) return;

  // The native integrity query reads the legacy queue. New payments live in
  // parity, whose failure can arrive before the local mirror is updated.
  const rows = parityItems.filter(row => row.tableName === 'payments' && row.recordId === issue.paymentId);
  if (!rows.length && issue.queueId == null) return;
  if (rows.some(row => row.status === 'failed' || row.status === 'conflict' ||
      (row.errorMessage && row.errorMessage.trim().toLowerCase() !== reason))) return;
  if (financialItems.some(row => row.entityId === issue.paymentId && row.status === 'failed') ||
      health.syncBlockerDetails?.some(row => row.paymentId === issue.paymentId || row.entityId === issue.paymentId ||
        (issue.queueId != null && row.queueId === issue.queueId)) ||
      health.orderNotices?.some(notice => notice.orderId === issue.orderId && notice.kind === 'payment_not_on_server')) return;
  return until;
};

const isWaitingParentIssueBlocking = (
  systemHealth: DiagnosticsSystemHealth,
  issue: SyncFinancialIntegrityIssue,
): boolean => {
  if (issue.parentHasRemoteIdentity) {
    return true;
  }

  if (!systemHealth.isOnline) {
    return false;
  }

  // A queue retry updates updatedAt. It must not make an old payment young again.
  const timestamp = issue.reasonCode === 'order_payment_waiting_parent'
    ? parseQueueTimestampMs(issue.createdAt)
    : parseQueueTimestampMs(issue.updatedAt) ?? parseQueueTimestampMs(issue.createdAt);
  if (timestamp === null || timestamp === undefined) {
    return true;
  }

  return Date.now() - timestamp >= WAITING_PARENT_BLOCKING_AGE_MS;
};

const buildIntegrityIssue = (
  systemHealth: DiagnosticsSystemHealth,
  issue: SyncFinancialIntegrityIssue,
): RecoveryIssue => {
  const common = {
    entityType: issue.entityType,
    entityId: issue.entityId,
    orderId: issue.orderId ?? null,
    orderNumber: issue.orderNumber ?? null,
    paymentId: issue.paymentId ?? null,
    adjustmentId: issue.adjustmentId ?? null,
    queueId: issue.queueId ?? null,
    params: {
      reasonCode: issue.reasonCode,
      suggestedFix: issue.suggestedFix,
      details: issue.details ?? issue.lastError ?? null,
      queueStatus: issue.queueStatus ?? null,
      entityType: issue.entityType,
      entityId: issue.entityId,
      paymentId: issue.paymentId ?? null,
      adjustmentId: issue.adjustmentId ?? null,
      lastError: issue.lastError ?? null,
      legacyParityRowId: issue.legacyParityRowId ?? null,
      shiftId: issue.shiftId ?? null,
      driverId: issue.driverId ?? null,
      shiftStatus: issue.shiftStatus ?? null,
      currency: issue.currency ?? null,
      recordedCashCents: issue.recordedCashCents ?? null,
      receiptCashCents: issue.receiptCashCents ?? null,
      differenceCents: issue.differenceCents ?? null,
      amount: ((issue.differenceCents ?? 0) / 100).toFixed(2),
      orderNumber: issue.orderNumber ?? issue.orderId ?? '—',
    },
  };

  switch (issue.reasonCode) {
    case 'courier_cash_missing_from_earning':
    case 'courier_cash_check_incomplete': {
      const family = issue.reasonCode === 'courier_cash_missing_from_earning' ? 'courierCashMissing' : 'courierCashIncomplete';
      return {
        id: `integrity-courier-${issue.entityId}`, code: issue.reasonCode,
        severity: 'warning', status: 'blocking',
        titleKey: `recovery.issues.${family}.title`,
        summaryKey: `recovery.issues.${family}.summary`,
        guidanceKey: `recovery.issues.${family}.guidance`,
        actions: [createContactDevAction()], ...common,
      };
    }
    case 'order_payment_waiting_parent':
      return {
        id: `integrity-order-payment-${issue.entityId}`,
        code: issue.reasonCode,
        severity: 'warning',
        status: isWaitingParentIssueBlocking(systemHealth, issue)
          ? 'blocking'
          : 'recovering',
        titleKey: 'recovery.issues.orderPaymentWaitingParent.title',
        summaryKey: 'recovery.issues.orderPaymentWaitingParent.summary',
        guidanceKey: 'recovery.issues.orderPaymentWaitingParent.guidance',
        actions: [createRepairWaitingParentPaymentsAction()],
        ...common,
      };
    case 'payment_adjustment_waiting_parent':
      return {
        id: `integrity-adjustment-parent-${issue.entityId}`,
        code: issue.reasonCode,
        severity: 'warning',
        status: isWaitingParentIssueBlocking(systemHealth, issue)
          ? 'blocking'
          : 'recovering',
        titleKey: 'recovery.issues.paymentAdjustmentWaitingParent.title',
        summaryKey: 'recovery.issues.paymentAdjustmentWaitingParent.summary',
        guidanceKey: 'recovery.issues.paymentAdjustmentWaitingParent.guidance',
        actions: [createRepairWaitingParentAdjustmentsAction()],
        ...common,
      };
    case 'legacy_financial_parity_orphan':
      return {
        id: `integrity-legacy-financial-orphan-${issue.entityType}-${issue.entityId}`,
        code: issue.reasonCode,
        severity: 'error',
        status: 'blocking',
        titleKey: 'recovery.issues.legacyFinancialParityOrphan.title',
        summaryKey: 'recovery.issues.legacyFinancialParityOrphan.summary',
        guidanceKey: 'recovery.issues.legacyFinancialParityOrphan.guidance',
        actions: [createClearLegacyFinancialOrphanAction(), createContactDevAction()],
        ...common,
      };
    case 'payment_adjustment_missing_canonical_remote_payment':
      return {
        id: `integrity-adjustment-canonical-${issue.entityId}`,
        code: issue.reasonCode,
        severity: 'error',
        status: 'blocking',
        titleKey: 'recovery.issues.paymentAdjustmentMissingCanonicalRemotePayment.title',
        summaryKey: 'recovery.issues.paymentAdjustmentMissingCanonicalRemotePayment.summary',
        guidanceKey: 'recovery.issues.paymentAdjustmentMissingCanonicalRemotePayment.guidance',
        actions: [createContactDevAction()],
        ...common,
      };
    default:
      return {
        id: `integrity-generic-${issue.entityType}-${issue.entityId}`,
        code: issue.reasonCode,
        severity: 'warning',
        status: 'blocking',
        titleKey: 'recovery.issues.financialIntegrity.title',
        summaryKey: 'recovery.issues.financialIntegrity.summary',
        guidanceKey: 'recovery.issues.financialIntegrity.guidance',
        actions: [createContactDevAction()],
        ...common,
      };
  }
};

const buildLegacyFinancialBulkIssue = (
  issues: SyncFinancialIntegrityIssue[],
): RecoveryIssue => {
  const paymentCount = issues.filter((issue) => issue.entityType === 'payment').length;
  const adjustmentCount = issues.filter((issue) => issue.entityType === 'payment_adjustment').length;
  return withKnownSolution(
    {
      id: 'integrity-legacy-financial-orphans-bulk',
      code: 'legacy_financial_parity_orphans_bulk',
      severity: 'error',
      status: 'blocking',
      entityType: 'financial',
      entityId: 'legacy_financial_parity_orphans',
      titleKey: 'recovery.issues.legacyFinancialParityOrphansBulk.title',
      summaryKey: 'recovery.issues.legacyFinancialParityOrphansBulk.summary',
      guidanceKey: 'recovery.issues.legacyFinancialParityOrphansBulk.guidance',
      actions: [createClearAllLegacyFinancialOrphansAction(), createContactDevAction()],
      params: {
        count: issues.length,
        paymentCount,
        adjustmentCount,
      },
    },
    RECOVERY_RECIPES.legacyFinancialBulkClear,
  );
};

const buildFinancialQueueIssues = (
  financialItems: SyncFinancialQueueItem[],
): RecoveryIssue[] => {
  const issues: RecoveryIssue[] = [];

  for (const item of financialItems) {
    if (item.status !== 'failed' || !item.lastError) {
      continue;
    }

    const normalizedError = item.lastError.toLowerCase();
    let code = 'financial_queue_failed';
    let actions: RecoveryActionDescriptor[] = [
      createRetryFinancialItemAction(),
      createContactDevAction(),
    ];

    if (
      item.entityType === 'payment_adjustment' &&
      normalizedError.includes('validation failed') &&
      normalizedError.includes('staff_id') &&
      normalizedError.includes('invalid uuid') &&
      normalizedError.includes('remote_payment_id') &&
      normalizedError.includes('canonical_payment_id')
    ) {
      code = 'financial_adjustment_legacy_validation';
      actions = [
        createRequeueFailedAdjustmentLegacyValidationRowsAction(),
        createRetryFinancialItemAction(),
      ];
    } else if (
      normalizedError.includes('/api/pos/payments/adjustments/sync') &&
      (normalizedError.includes('404') ||
        normalizedError.includes('not found') ||
        normalizedError.includes('endpoint'))
    ) {
      code = 'financial_adjustment_missing_endpoint';
      actions = [
        createRequeueFailedAdjustmentMissingEndpointRowsAction(),
        createRetryFinancialItemAction(),
      ];
    } else if (normalizedError.includes('validation')) {
      code = 'financial_validation_failed';
      actions = [createContactDevAction()];
    } else if (
      (item.entityType === 'shift_expense' || item.entityType === 'staff_payment') &&
      (
        normalizedError.includes('cashier shift') ||
        normalizedError.includes('staff_shift_id') ||
        normalizedError.includes('parent shift') ||
        normalizedError.includes('shift not found on backend')
      )
    ) {
      code = 'financial_shift_dependency_failed';
      actions = [
        createRequeueFailedFinancialShiftRowsAction(),
        createRetryFinancialItemAction(),
      ];
    }

    issues.push({
      id: `financial-queue-${item.queueId}`,
      code,
      severity: 'warning',
      status: 'blocking',
      entityType: item.entityType,
      entityId: item.entityId,
      titleKey: 'recovery.issues.financialQueueFailed.title',
      summaryKey: 'recovery.issues.financialQueueFailed.summary',
      guidanceKey: 'recovery.issues.financialQueueFailed.guidance',
      actions,
      params: {
        queueStatus: item.status,
        lastError: item.lastError,
        operation: item.operation,
      },
      queueId: item.queueId,
    });
  }

  return issues;
};

const buildFallbackIssue = (
  systemHealth: DiagnosticsSystemHealth,
  issues: RecoveryIssue[],
): RecoveryIssue | null => {
  const totalBacklog = actionableSyncBacklogTotal(systemHealth.syncBacklog);
  const parityTotal = systemHealth.parityQueueStatus?.total ?? 0;
  if (issues.length > 0 || (totalBacklog <= 0 && parityTotal <= 0)) {
    return null;
  }

  return {
    id: 'sync-fallback-contact-dev',
    code: 'contact_dev_required',
    severity: 'warning',
    status: 'blocking',
    entityType: 'sync',
    entityId: 'fallback',
    titleKey: 'recovery.issues.contactDevFallback.title',
    summaryKey: 'recovery.issues.contactDevFallback.summary',
    guidanceKey: 'recovery.issues.contactDevFallback.guidance',
    actions: [createContactDevAction()],
    params: {
      totalBacklog,
      parityTotal,
    },
  };
};

const getLegacyFinancialParityKey = (
  issue: Pick<
    SyncFinancialIntegrityIssue,
    'reasonCode' | 'entityType' | 'entityId' | 'paymentId' | 'adjustmentId'
  >,
): string | null => {
  if (issue.reasonCode !== 'legacy_financial_parity_orphan') {
    return null;
  }

  if (issue.entityType === 'payment') {
    return `payments:${issue.paymentId ?? issue.entityId}`;
  }

  if (issue.entityType === 'payment_adjustment') {
    return `payment_adjustments:${issue.adjustmentId ?? issue.entityId}`;
  }

  return null;
};

function buildPrinterBrandRecoveryIssues(health: DiagnosticsSystemHealth | null): RecoveryIssue[] {
  if (health?.printerStatus?.configured === false) return [];
  return (health?.printerStatus?.brandRecovery ?? []).flatMap(observation => {
    const age = Date.now() - Date.parse(observation.observedAt);
    if (!Number.isFinite(age) || age < 0 || age > 60_000 || observation.code !== 'printer.brand_probe_unanswered') { return []; }
    return [withKnownSolution({ id: `printer-brand:${observation.printerId}`, code: observation.code,
      severity: 'warning', status: 'blocking', entityType: 'printer', entityId: observation.printerId,
      titleKey: 'recovery.recipes.restoreLastKnownPrinterBrand.title',
      summaryKey: 'recovery.recipes.restoreLastKnownPrinterBrand.explanation',
      guidanceKey: 'recovery.recipes.restoreLastKnownPrinterBrand.verification',
      params: { configuredPrinterRef: observation.configuredPrinterRef },
      actions: [createAction('restoreLastKnownPrinterBrand', 'recovery.recipes.restoreLastKnownPrinterBrand.label'), createContactDevAction()],
    }, RECOVERY_RECIPES.restoreLastKnownPrinterBrand)];
  });
}

export function buildSyncRecoveryIssues({
  systemHealth,
  lastParitySync,
  parityItems = [],
  financialItems = [],
  integrity,
  localizePaymentBlocker,
}: BuildSyncRecoveryIssuesInput): BuildSyncRecoveryIssuesResult {
  if (!systemHealth) {
    return {
      issues: [],
      counts: { blocking: 0, recovering: 0, total: 0 },
    };
  }

  const issues: RecoveryIssue[] = [];
  const corrections = (systemHealth.orderNotices ?? []).filter(notice => notice.kind === 'customer_correction_refused');
  if (systemHealth.orderNoticeGate?.status === 'unavailable') {
    pushIssue(issues, {
      id: 'order-notice-check-unavailable', code: 'issue_check_unavailable',
      severity: 'warning', status: 'blocking', entityType: 'sync', entityId: 'order-notice-check',
      titleKey: 'orderSyncNotice.needsAction', summaryKey: 'orderSyncNotice.checkUnavailableHealth',
      guidanceKey: 'orderSyncNotice.checkUnavailableGuidance',
      actions: [createContactDevAction()],
    });
  }
  for (const notice of corrections) { pushIssue(issues, customerCorrectionIssue(notice)); }
  parityItems = parityItems.filter(item => !corrections.some(notice => notice.queueId === item.id));
  const legacyFinancialParityRows = new Set(
    parityItems
      .filter((item) => LEGACY_FINANCIAL_PARITY_TABLES.has(item.tableName))
      .map((item) => `${item.tableName}:${item.recordId}`),
  );
  const integrityIssues = (integrity?.issues ?? []).filter((issue) => {
    const legacyParityKey = getLegacyFinancialParityKey(issue);
    if (!legacyParityKey) {
      return true;
    }

    return legacyFinancialParityRows.has(legacyParityKey);
  });
  const suppressedLegacyFinancialRows = new Set<string>();
  for (const item of financialItems) {
    if (item.entityType === 'payment') {
      suppressedLegacyFinancialRows.add(`payments:${item.entityId}`);
    } else if (item.entityType === 'payment_adjustment') {
      suppressedLegacyFinancialRows.add(`payment_adjustments:${item.entityId}`);
    }
  }
  for (const issue of integrityIssues) {
    if (issue.entityType === 'payment') {
      suppressedLegacyFinancialRows.add(`payments:${issue.paymentId ?? issue.entityId}`);
    } else if (issue.entityType === 'payment_adjustment') {
      suppressedLegacyFinancialRows.add(
        `payment_adjustments:${issue.adjustmentId ?? issue.entityId}`,
      );
    }
  }
  const paymentTotalConflictResult = buildPaymentTotalConflictIssues(parityItems);
  for (const suppressedRow of paymentTotalConflictResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const invalidDriverOrderResult = buildInvalidDriverOrderIssues(parityItems);
  for (const suppressedRow of invalidDriverOrderResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const orderUpdateParentWaitResult = buildOrderUpdateParentWaitIssues(parityItems);
  for (const suppressedRow of orderUpdateParentWaitResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const orderUpdateReplayResult = buildOrderUpdateReplayBlockerIssues(parityItems);
  for (const suppressedRow of orderUpdateReplayResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const catalogAvailabilityResult = buildCatalogAvailabilityIssues(parityItems);
  for (const suppressedRow of catalogAvailabilityResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const customerAddressDefaultConflictResult = buildCustomerAddressDefaultConflictIssues(parityItems);
  for (const suppressedRow of customerAddressDefaultConflictResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const duplicateCustomerConflictResult = buildDuplicateCustomerConflictIssues(parityItems);
  for (const suppressedRow of duplicateCustomerConflictResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const appointmentScheduleConfirmationResult = buildAppointmentScheduleConfirmationIssues(parityItems);
  for (const suppressedRow of appointmentScheduleConfirmationResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const remoteHandoverFrozenResult = buildRemoteHandoverFrozenIssues(parityItems);
  for (const suppressedRow of remoteHandoverFrozenResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const legacyEditReviewResult = buildLegacyEditReviewIssues(parityItems);
  for (const suppressedRow of legacyEditReviewResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const zReportHeldResult = buildZReportHeldForPhoneShiftsIssues(parityItems);
  for (const suppressedRow of zReportHeldResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  // After the specific customer recipes: whatever customer-directory row they
  // did not cover gets the general non-blocking customer card.
  const customerDirectoryFailureResult = buildCustomerDirectoryFailureIssues(
    parityItems,
    suppressedLegacyFinancialRows,
  );
  for (const suppressedRow of customerDirectoryFailureResult.suppressedRows) {
    suppressedLegacyFinancialRows.add(suppressedRow);
  }
  const hasSpecificParityRecoveryIssue =
    paymentTotalConflictResult.issues.length > 0 ||
    invalidDriverOrderResult.issues.length > 0 ||
    orderUpdateParentWaitResult.issues.length > 0 ||
    orderUpdateReplayResult.issues.length > 0 ||
    catalogAvailabilityResult.issues.length > 0 ||
    customerAddressDefaultConflictResult.issues.length > 0 ||
    duplicateCustomerConflictResult.issues.length > 0 ||
    appointmentScheduleConfirmationResult.issues.length > 0 ||
    remoteHandoverFrozenResult.issues.length > 0 ||
    legacyEditReviewResult.issues.length > 0 ||
    zReportHeldResult.issues.length > 0 ||
    customerDirectoryFailureResult.issues.length > 0;
  for (const issue of buildPrinterBrandRecoveryIssues(systemHealth)) { pushIssue(issues, issue); }
  pushIssue(issues, buildMissingCredentialIssue(systemHealth, lastParitySync));
  for (const issue of buildCheckoutPaymentBlockerIssues(systemHealth, localizePaymentBlocker)) {
    pushIssue(issues, issue);
  }
  for (const issue of buildParkedCheckoutIssues(systemHealth)) {
    pushIssue(issues, issue);
  }
  pushIssue(issues, buildInvalidOrdersIssue(systemHealth));
  // A specific recipe only replaces the general warning when it covers the
  // entire observed queue. A truncated sample or another failure stays visible.
  const specificRecipesCoverQueue = hasSpecificParityRecoveryIssue &&
    parityItems.length > 0 &&
    (systemHealth.parityQueueStatus?.total ?? parityItems.length) <= parityItems.length &&
    parityItems.every(item => suppressedLegacyFinancialRows.has(`${item.tableName}:${item.recordId}`));
  if (!specificRecipesCoverQueue) {
    pushIssue(issues, buildParityProcessorIssue(systemHealth, parityItems, lastParitySync));
  }

  const diagnosticBlockers = buildSyncBlockerIssues(systemHealth);
  for (const issue of paymentTotalConflictResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of invalidDriverOrderResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of orderUpdateParentWaitResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of orderUpdateReplayResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of catalogAvailabilityResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of customerAddressDefaultConflictResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of duplicateCustomerConflictResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of appointmentScheduleConfirmationResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of remoteHandoverFrozenResult.issues) {
    pushIssue(issues, issue);
  }
  for (const issue of legacyEditReviewResult.issues) {
    pushIssue(issues, issue);
  }
  // The closeout blocker of the same held Z already names it.
  const heldZBlockerEntities = new Set(
    (systemHealth.syncBlockerDetails ?? [])
      .filter((blocker) => unitShiftsQueueReasonNames(blocker.blockerReason) !== null)
      .map((blocker) => blocker.entityId),
  );
  for (const issue of zReportHeldResult.issues) {
    if (!heldZBlockerEntities.has(issue.entityId)) {
      pushIssue(issues, issue);
    }
  }
  for (const issue of customerDirectoryFailureResult.issues) {
    pushIssue(issues, issue);
  }
  const exactParityRows = new Map<string, DesktopRecoveryIssue>();
  for (const issue of issues) {
    const row = issue.params?.sampleItemId ?? issue.params?.queueId;
    if (typeof row === 'string' && issue.entityType !== 'parity_module') {
      const grouped: DesktopRecoveryIssue = issue;
      grouped.businessEventKey = `parity_sync_queue:${row}`;
      exactParityRows.set(row, grouped);
    }
  }
  for (const issue of diagnosticBlockers) {
    const row = issue.params?.sampleItemId;
    const specific = typeof row === 'string' ? exactParityRows.get(row) : undefined;
    if (specific) {
      specific.collectorIssueIds = [...(specific.collectorIssueIds ?? []), issue.id];
    } else {
      pushIssue(issues, issue);
      if (typeof row === 'string') exactParityRows.set(row, issue);
    }
  }
  // The parity list can extend beyond the shorter diagnostic sample.
  for (const item of parityItems) {
    if (item.status !== 'conflict' || exactParityRows.has(item.id)) continue;
    const [issue] = buildSyncBlockerIssues({ ...systemHealth, syncBlockerDetails: [{
      queue: 'parity_sync_queue', queueItemId: item.id, entityId: item.recordId,
      entityType: item.tableName, operation: item.operation, queueStatus: item.status,
      blockerReason: item.errorMessage ?? 'sync_blocker',
    }] });
    pushIssue(issues, issue);
    exactParityRows.set(item.id, issue);
  }
  const aggregateCollectors = buildParityModuleIssues(parityItems, suppressedLegacyFinancialRows);
  for (const issue of aggregateCollectors) {
    const sameModule = parityItems.filter(item => (item.moduleType || 'orders') === issue.params?.moduleType);
    const grouped = sameModule.filter(item => exactParityRows.has(item.id));
    if (grouped.length && (issue.code === 'parity_module_conflict_items' ||
      (issue.code === 'parity_module_failed_items' &&
        sameModule.filter(item => item.status === 'failed').every(item => exactParityRows.has(item.id))))) {
      for (const item of grouped) {
        const exact = exactParityRows.get(item.id)!;
        exact.collectorIssueIds = [...(exact.collectorIssueIds ?? []), issue.id];
      }
      continue;
    }
    pushIssue(issues, issue);
  }
  const legacyFinancialOrphans = integrityIssues.filter(
    (issue) => issue.reasonCode === 'legacy_financial_parity_orphan',
  );
  if (legacyFinancialOrphans.length > 1) {
    pushIssue(issues, buildLegacyFinancialBulkIssue(legacyFinancialOrphans));
  }
  for (const integrityIssue of integrityIssues) {
    if (
      legacyFinancialOrphans.length > 1 &&
      integrityIssue.reasonCode === 'legacy_financial_parity_orphan'
    ) {
      continue;
    }
    const issue: DesktopRecoveryIssue = buildIntegrityIssue(systemHealth, integrityIssue);
    if (integrityIssue.reasonCode === 'order_payment_waiting_parent') {
      const until = paymentOrderWaitUntil(integrityIssue, parityItems, financialItems, systemHealth);
      if (until !== undefined) {
        issue.orderWaitUntilMs = until;
        issue.status = 'recovering';
      }
    }
    pushIssue(issues, issue);
  }
  for (const issue of buildFinancialQueueIssues(financialItems)) {
    pushIssue(issues, issue);
  }

  pushIssue(issues, buildFallbackIssue(systemHealth, issues));

  const processor = issues.find(issue => issue.code === 'parity_processor_stalled_zero_progress');
  if (processor && exactParityRows.size && parityItems.every(row => exactParityRows.has(row.id)) &&
      (systemHealth.parityQueueStatus?.total ?? parityItems.length) <= exactParityRows.size) {
    issues.splice(issues.indexOf(processor), 1);
    for (const exact of exactParityRows.values()) {
      exact.collectorIssueIds = [...(exact.collectorIssueIds ?? []), processor.id];
    }
  }
  const legacyEvents = new Map<string, DesktopRecoveryIssue>();
  const groupedIssues: DesktopRecoveryIssue[] = [];
  for (const issue of issues as DesktopRecoveryIssue[]) {
    const key = issue.businessEventKey ?? (issue.queueId == null ? undefined : `sync_queue:${issue.queueId}`);
    if (!key?.startsWith('sync_queue:')) {
      groupedIssues.push(issue);
      continue;
    }
    issue.businessEventKey = key;
    const earlier = legacyEvents.get(key);
    if (earlier && earlier.id.startsWith('sync-blocker-')) {
      issue.collectorIssueIds = [...(earlier.collectorIssueIds ?? []), earlier.id];
      groupedIssues[groupedIssues.indexOf(earlier)] = issue;
      legacyEvents.set(key, issue);
    } else if (earlier) {
      earlier.collectorIssueIds = [...(earlier.collectorIssueIds ?? []), issue.id];
    } else {
      groupedIssues.push(issue);
      legacyEvents.set(key, issue);
    }
  }
  const blocking = groupedIssues.filter((issue) => issue.status === 'blocking').length;
  const recovering = groupedIssues.filter((issue) => issue.status === 'recovering').length;

  return {
    issues: groupedIssues,
    counts: {
      blocking,
      recovering,
      total: groupedIssues.length,
    },
  };
}
