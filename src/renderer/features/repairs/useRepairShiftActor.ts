import { useEffect } from 'react'

import { storeLacksRepairs, useStoreLacks } from '../../services/store-acquisitions'
import { clearRepairShiftActor, ensureRepairShiftActor, type RepairShiftActorBridge } from './shift-actor'

/**
 * Keeps the person on shift published as the repair actor. A till that knows its
 * store has no repairs publishes nobody.
 */
export function useRepairShiftActor(bridge: RepairShiftActorBridge, shiftStaffId: string | null, operatorSignIn?: string, finishing = false): void {
  const noRepairs = useStoreLacks(storeLacksRepairs)
  const staffId = noRepairs && !finishing ? null : shiftStaffId
  useEffect(() => {
    if (!staffId) {
      clearRepairShiftActor()
      return
    }
    void ensureRepairShiftActor(bridge, staffId)
  }, [bridge, staffId, operatorSignIn])
}
