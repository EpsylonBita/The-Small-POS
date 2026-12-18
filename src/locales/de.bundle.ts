import { mergeLocaleLayers } from './merge';
import deBase from './de.json';
import deHotfix from './overlays/de.sync-hotfix.json';
import deTableCheck from './overlays/de.table-check.json';
import deSupport from './support/de.json';
import deSettingsWorkflow from './overlays/de.settings-workflow.json';
import deOnboarding from './overlays/de.onboarding.json';
import deShiftWorkflow from './overlays/de.shift-workflow-fixes.json';
import deRoomWorkflow from './overlays/de.room-workflow-fixes.json';
import deScheduleWorkflow from './overlays/de.schedule-workflow-fixes.json';
import deWorkflowAudit from './overlays/de.workflow-audit.json';
import dePlatforms from './overlays/de.platforms.json';
import deCafeLan from './overlays/de.cafe-lan.json';
import deCheckoutRecovery from './overlays/de.checkout-recovery.json';
import deOfflineCheckIn from './overlays/de.offline-check-in.json';
import dePhoneShiftHandover from './overlays/de.phone-shift-handover.json';
import deTillHealth from './overlays/de.till-health.json';
import deRepairMoney from './overlays/de.repair-money-fixes.json';
import deZDrawerFixes from './overlays/de.z-drawer-fixes.json';
import saleInvoiceUi from '../../../shared/pos/sale-invoice-ui.json';
import deWordsFixes from './overlays/de.words-fixes.json';
import deCrashRecoveryFixes from './overlays/de.crash-recovery-fixes.json';
import deRetailTills from './overlays/de.retail-tills-fixes.json';

export default mergeLocaleLayers(
  deBase,
  deHotfix,
  deTableCheck,
  { support: deSupport },
  deSettingsWorkflow,
  deOnboarding,
  deShiftWorkflow,
  deRoomWorkflow,
  deScheduleWorkflow,
  deWorkflowAudit,
  dePlatforms,
  deCafeLan,
  deCheckoutRecovery,
  deOfflineCheckIn,
  dePhoneShiftHandover,
  deTillHealth,
  deRepairMoney,
  deZDrawerFixes,
  { saleInvoice: saleInvoiceUi.de },
  deWordsFixes,
  deCrashRecoveryFixes,
  deRetailTills,
);
