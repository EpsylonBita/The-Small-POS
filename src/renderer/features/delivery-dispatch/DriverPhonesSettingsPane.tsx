// Settings → Devices → «Κινητά διανομέων» (founder, 06/12/2026: «Στις Ρυθμίσεις»). The same screen the
// delivery page's button opens, inside the Settings pane, so the store finds the dispatch switch
// next to the waiter phones. The signed-in staff member acts, as on the delivery page.
import { useShift } from '../../contexts/shift-context';
import DriverPhonesView from './DriverPhonesView';

export default function DriverPhonesSettingsPane({ onModuleLost }: { onModuleLost: () => void }) {
  const { staff } = useShift();
  return (
    <DriverPhonesView
      key={JSON.stringify([staff?.organizationId, staff?.branchId, staff?.terminalId, staff?.databaseStaffId])}
      embedded
      actorStaffId={staff?.databaseStaffId ?? null}
      onModuleLost={onModuleLost}
    />
  );
}
