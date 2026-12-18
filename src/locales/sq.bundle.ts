import { mergeLocaleLayers } from './merge';
import sqBase from './sq.json';
import sqHotfix from './overlays/sq.sync-hotfix.json';
import sqTableCheck from './overlays/sq.table-check.json';
import sqSupport from './support/sq.json';
import sqSettingsWorkflow from './overlays/sq.settings-workflow.json';
import sqOnboarding from './overlays/sq.onboarding.json';
import sqShiftWorkflow from './overlays/sq.shift-workflow-fixes.json';
import sqRoomWorkflow from './overlays/sq.room-workflow-fixes.json';
import sqScheduleWorkflow from './overlays/sq.schedule-workflow-fixes.json';
import sqWorkflowAudit from './overlays/sq.workflow-audit.json';
import sqPlatforms from './overlays/sq.platforms.json';
import sqCafeLan from './overlays/sq.cafe-lan.json';
import sqCheckoutRecovery from './overlays/sq.checkout-recovery.json';
import sqOfflineCheckIn from './overlays/sq.offline-check-in.json';
import sqPhoneShiftHandover from './overlays/sq.phone-shift-handover.json';
import sqTillHealth from './overlays/sq.till-health.json';
import sqRepairMoney from './overlays/sq.repair-money-fixes.json';
import sqZDrawerFixes from './overlays/sq.z-drawer-fixes.json';
import saleInvoiceUi from '../../../shared/pos/sale-invoice-ui.json';
import sqWordsFixes from './overlays/sq.words-fixes.json';
import sqCrashRecoveryFixes from './overlays/sq.crash-recovery-fixes.json';
import sqRetailTills from './overlays/sq.retail-tills-fixes.json';

export default mergeLocaleLayers(
  sqBase,
  sqHotfix,
  sqTableCheck,
  { support: sqSupport },
  sqSettingsWorkflow,
  sqOnboarding,
  sqShiftWorkflow,
  sqRoomWorkflow,
  sqScheduleWorkflow,
  sqWorkflowAudit,
  sqPlatforms,
  sqCafeLan,
  sqCheckoutRecovery,
  sqOfflineCheckIn,
  sqPhoneShiftHandover,
  sqTillHealth,
  sqRepairMoney,
  sqZDrawerFixes,
  { saleInvoice: saleInvoiceUi.sq },
  sqWordsFixes,
  sqCrashRecoveryFixes,
  sqRetailTills,
);
