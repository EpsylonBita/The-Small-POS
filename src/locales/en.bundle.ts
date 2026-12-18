import { mergeLocaleLayers } from './merge';
import enBase from './en.json';
import enHotfix from './overlays/en.sync-hotfix.json';
import enTableCheck from './overlays/en.table-check.json';
import enSupport from './support/en.json';
import enSettingsWorkflow from './overlays/en.settings-workflow.json';
import enOnboarding from './overlays/en.onboarding.json';
import enShiftWorkflow from './overlays/en.shift-workflow-fixes.json';
import enRoomWorkflow from './overlays/en.room-workflow-fixes.json';
import enScheduleWorkflow from './overlays/en.schedule-workflow-fixes.json';
import enWorkflowAudit from './overlays/en.workflow-audit.json';
import enPlatforms from './overlays/en.platforms.json';
import enCafeLan from './overlays/en.cafe-lan.json';
import enCheckoutRecovery from './overlays/en.checkout-recovery.json';
import enOfflineCheckIn from './overlays/en.offline-check-in.json';
import enPhoneShiftHandover from './overlays/en.phone-shift-handover.json';
import enTillHealth from './overlays/en.till-health.json';
import enRepairMoney from './overlays/en.repair-money-fixes.json';
import enZDrawerFixes from './overlays/en.z-drawer-fixes.json';
import saleInvoiceUi from '../../../shared/pos/sale-invoice-ui.json';
import enWordsFixes from './overlays/en.words-fixes.json';
import enCrashRecoveryFixes from './overlays/en.crash-recovery-fixes.json';
import enRetailTills from './overlays/en.retail-tills-fixes.json';

export default mergeLocaleLayers(
  enBase,
  enHotfix,
  enTableCheck,
  { support: enSupport },
  enSettingsWorkflow,
  enOnboarding,
  enShiftWorkflow,
  enRoomWorkflow,
  enScheduleWorkflow,
  enWorkflowAudit,
  enPlatforms,
  enCafeLan,
  enCheckoutRecovery,
  enOfflineCheckIn,
  enPhoneShiftHandover,
  enTillHealth,
  enRepairMoney,
  enZDrawerFixes,
  { saleInvoice: saleInvoiceUi.en },
  enWordsFixes,
  enCrashRecoveryFixes,
  enRetailTills,
);
