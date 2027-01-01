import { useMemo } from 'react'
import { useOptionalShift } from '../../contexts/shift-context'
import { CustomerMessagingService, customerMessagingService } from './service'

/** Native resolves a device PIN to this shift's hosted check-in on each request. */
export function useCustomerMessagingService() {
  const shift = useOptionalShift()
  const active = shift?.isShiftActive ? shift.activeShift : null
  const staffId = active?.staff_id
  const service = useMemo(
    () => staffId ? new CustomerMessagingService(undefined, staffId) : customerMessagingService,
    [staffId, active?.id],
  )
  return { service, actorKey: `${staffId}:${active?.id}` }
}
