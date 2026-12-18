import { mergeLocaleLayers } from './merge';
import elBase from './el.json';
import elHotfix from './overlays/el.sync-hotfix.json';
import elTableCheck from './overlays/el.table-check.json';
import elSupport from './support/el.json';
import elSettingsWorkflow from './overlays/el.settings-workflow.json';
import elOnboarding from './overlays/el.onboarding.json';
import elShiftWorkflow from './overlays/el.shift-workflow-fixes.json';
import elRoomWorkflow from './overlays/el.room-workflow-fixes.json';
import elScheduleWorkflow from './overlays/el.schedule-workflow-fixes.json';
import elWorkflowAudit from './overlays/el.workflow-audit.json';
import elPlatforms from './overlays/el.platforms.json';
import elCafeLan from './overlays/el.cafe-lan.json';
import elCheckoutRecovery from './overlays/el.checkout-recovery.json';
import elOfflineCheckIn from './overlays/el.offline-check-in.json';
import elPhoneShiftHandover from './overlays/el.phone-shift-handover.json';
import elTillHealth from './overlays/el.till-health.json';
import elRepairMoney from './overlays/el.repair-money-fixes.json';
import elZDrawerFixes from './overlays/el.z-drawer-fixes.json';
import saleInvoiceUi from '../../../shared/pos/sale-invoice-ui.json';
import elWordsFixes from './overlays/el.words-fixes.json';
import elCrashRecoveryFixes from './overlays/el.crash-recovery-fixes.json';
import elRetailTills from './overlays/el.retail-tills-fixes.json';

export default mergeLocaleLayers(
  elBase,
  elHotfix,
  elTableCheck,
  { support: elSupport },
  elSettingsWorkflow,
  elOnboarding,
  elShiftWorkflow,
  elRoomWorkflow,
  elScheduleWorkflow,
  elWorkflowAudit,
  elPlatforms,
  elCafeLan,
  elCheckoutRecovery,
  elOfflineCheckIn,
  elPhoneShiftHandover,
  elTillHealth,
  elRepairMoney,
  elZDrawerFixes,
  { saleInvoice: saleInvoiceUi.el },
  elWordsFixes,
  elCrashRecoveryFixes,
  elRetailTills,
);
