import { mergeLocaleLayers } from './merge';
import frBase from './fr.json';
import frHotfix from './overlays/fr.sync-hotfix.json';
import frTableCheck from './overlays/fr.table-check.json';
import frSupport from './support/fr.json';
import frSettingsWorkflow from './overlays/fr.settings-workflow.json';
import frOnboarding from './overlays/fr.onboarding.json';
import frShiftWorkflow from './overlays/fr.shift-workflow-fixes.json';
import frRoomWorkflow from './overlays/fr.room-workflow-fixes.json';
import frScheduleWorkflow from './overlays/fr.schedule-workflow-fixes.json';
import frWorkflowAudit from './overlays/fr.workflow-audit.json';
import frPlatforms from './overlays/fr.platforms.json';
import frCafeLan from './overlays/fr.cafe-lan.json';
import frCheckoutRecovery from './overlays/fr.checkout-recovery.json';
import frOfflineCheckIn from './overlays/fr.offline-check-in.json';
import frPhoneShiftHandover from './overlays/fr.phone-shift-handover.json';
import frTillHealth from './overlays/fr.till-health.json';
import frRepairMoney from './overlays/fr.repair-money-fixes.json';
import frZDrawerFixes from './overlays/fr.z-drawer-fixes.json';
import saleInvoiceUi from '../../../shared/pos/sale-invoice-ui.json';
import frWordsFixes from './overlays/fr.words-fixes.json';
import frCrashRecoveryFixes from './overlays/fr.crash-recovery-fixes.json';
import frRetailTills from './overlays/fr.retail-tills-fixes.json';

export default mergeLocaleLayers(
  frBase,
  frHotfix,
  frTableCheck,
  { support: frSupport },
  frSettingsWorkflow,
  frOnboarding,
  frShiftWorkflow,
  frRoomWorkflow,
  frScheduleWorkflow,
  frWorkflowAudit,
  frPlatforms,
  frCafeLan,
  frCheckoutRecovery,
  frOfflineCheckIn,
  frPhoneShiftHandover,
  frTillHealth,
  frRepairMoney,
  frZDrawerFixes,
  { saleInvoice: saleInvoiceUi.fr },
  frWordsFixes,
  frCrashRecoveryFixes,
  frRetailTills,
);
