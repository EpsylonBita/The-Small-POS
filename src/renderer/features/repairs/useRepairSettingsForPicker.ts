import { useEffect, useState } from 'react'

import { repairStore } from './store'

/**
 * Whether the store offers Quick Service is read each time (+) opens, as on
 * Android (`useQuickServiceEnabled`): before somebody is on shift, nobody may
 * read it. True once this opening's read is over; a failed one keeps Quick
 * Service hidden but counts, so that a lone option can open by itself.
 */
export function useRepairSettingsForPicker(pickerOpen: boolean): boolean {
  const [read, setRead] = useState(false)
  useEffect(() => {
    if (!pickerOpen) return
    let cancelled = false
    void repairStore.getState().loadSettings().catch(() => {}).finally(() => {
      if (!cancelled) setRead(true)
    })
    return () => {
      cancelled = true
      setRead(false)
    }
  }, [pickerOpen])
  return read
}
