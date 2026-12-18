import { mergeLocaleLayers } from './merge';
import itBase from './it.json';
import itHotfix from './overlays/it.sync-hotfix.json';
import itTableCheck from './overlays/it.table-check.json';
import itSupport from './support/it.json';
import itSettingsWorkflow from './overlays/it.settings-workflow.json';
import itOnboarding from './overlays/it.onboarding.json';
import itShiftWorkflow from './overlays/it.shift-workflow-fixes.json';
import itRoomWorkflow from './overlays/it.room-workflow-fixes.json';
import itScheduleWorkflow from './overlays/it.schedule-workflow-fixes.json';
import itWorkflowAudit from './overlays/it.workflow-audit.json';
import itPlatforms from './overlays/it.platforms.json';
import itCafeLan from './overlays/it.cafe-lan.json';
import itCheckoutRecovery from './overlays/it.checkout-recovery.json';
import itOfflineCheckIn from './overlays/it.offline-check-in.json';
import itPhoneShiftHandover from './overlays/it.phone-shift-handover.json';
import itTillHealth from './overlays/it.till-health.json';
import itRepairMoney from './overlays/it.repair-money-fixes.json';
import itZDrawerFixes from './overlays/it.z-drawer-fixes.json';
import saleInvoiceUi from '../../../shared/pos/sale-invoice-ui.json';
import itWordsFixes from './overlays/it.words-fixes.json';
import itCrashRecoveryFixes from './overlays/it.crash-recovery-fixes.json';
import itRetailTills from './overlays/it.retail-tills-fixes.json';

export default mergeLocaleLayers(
  itBase,
  itHotfix,
  itTableCheck,
  { support: itSupport },
  itSettingsWorkflow,
  itOnboarding,
  itShiftWorkflow,
  itRoomWorkflow,
  itScheduleWorkflow,
  itWorkflowAudit,
  itPlatforms,
  itCafeLan,
  itCheckoutRecovery,
  itOfflineCheckIn,
  itPhoneShiftHandover,
  itTillHealth,
  itRepairMoney,
  itZDrawerFixes,
  { saleInvoice: saleInvoiceUi.it },
  itWordsFixes,
  itCrashRecoveryFixes,
  itRetailTills,
);
