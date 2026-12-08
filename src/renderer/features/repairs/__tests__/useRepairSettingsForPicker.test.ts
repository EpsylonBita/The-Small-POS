import { act, cleanup, renderHook, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'

const loadSettings = vi.hoisted(() => vi.fn())
vi.mock('../store', () => ({ repairStore: { getState: () => ({ loadSettings }) } }))

import { useRepairSettingsForPicker } from '../useRepairSettingsForPicker'

// The dashboard read the repair settings once, when it opened: usually before anybody was on shift, so Quick Service
// was never offered. Founder, 08/12/2026: Repairs on Windows work like on Android, which reads them with each (+).
const picker = (open: boolean) => renderHook(({ isOpen }) => useRepairSettingsForPicker(isOpen), { initialProps: { isOpen: open } })
beforeEach(() => { loadSettings.mockReset().mockResolvedValue(true) })
afterEach(() => cleanup())

it('reads nothing until (+) opens, and reads again with each opening', async () => {
  const view = picker(false)
  await act(async () => {})
  expect(loadSettings).not.toHaveBeenCalled()
  view.rerender({ isOpen: true })
  expect(view.result.current).toBe(false)
  await waitFor(() => expect(view.result.current).toBe(true))
  view.rerender({ isOpen: false })
  expect(view.result.current).toBe(false)
  view.rerender({ isOpen: true })
  await waitFor(() => expect(view.result.current).toBe(true))
  expect(loadSettings).toHaveBeenCalledTimes(2)
})

it('counts a failed read, so that a lone option still opens', async () => {
  loadSettings.mockRejectedValue(new Error('REPAIR_STAFF_SESSION_REQUIRED'))
  const view = picker(true)
  await waitFor(() => expect(view.result.current).toBe(true))
})

it('an answer to an opening that has ended says nothing about the next one', async () => {
  let finish!: (value: boolean) => void
  loadSettings.mockImplementationOnce(() => new Promise<boolean>((resolve) => { finish = resolve }))
  const view = picker(true)
  view.rerender({ isOpen: false })
  loadSettings.mockImplementationOnce(() => new Promise<boolean>(() => {}))
  view.rerender({ isOpen: true })
  await act(async () => finish(true))
  expect(view.result.current).toBe(false)
})
