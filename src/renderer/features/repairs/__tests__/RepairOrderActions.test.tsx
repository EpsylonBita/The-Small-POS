import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import i18next from 'i18next'
import { I18nextProvider } from 'react-i18next'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import en from '../../../../locales/en.json'
import { RepairOrderActions } from '../RepairOrderActions'

const store = vi.hoisted(() => ({
  selectedRepairId: 'ticket', scopeToken: 'scope-A', epoch: 1,
  selectRepair: vi.fn(), executeCommand: vi.fn(), loadWorkspace: vi.fn(),
  workspace: {
    scopeToken: 'scope-A',
    repair: { id: 'ticket', version: 5, status: 'received', priority: 'normal', title: 'A broken screen' },
    lines: [] as { partState: string }[], syncState: 'synced', capabilities: { read: true, update: true, cancel: true }, allowedTransitions: ['cancelled'],
    customer: { displayName: 'Alex' }, device: { label: 'Camera' },
  },
}))
vi.mock('../store', () => ({ repairStore: { getState: () => store } }))
vi.mock('../useDashboardRepairs', () => ({ dashboardRepairSession: () => 'staff' }))
vi.mock('../../../contexts/i18n-context', () => ({ useI18n: () => ({ t: (key: string) => key }) }))
vi.mock('../../../components/ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ isOpen, children }: { isOpen: boolean; children: React.ReactNode }) => isOpen ? <div role="dialog">{children}</div> : null,
}))

const instance = i18next.createInstance()
void instance.init({ lng: 'en', resources: { en: { translation: en } } })

function show(connectivity: 'online' | 'offline' = 'online') {
  const onClear = vi.fn()
  const onChanged = vi.fn()
  render(<I18nextProvider i18n={instance}>
    <RepairOrderActions row={{ id: 'ticket', version: 5, status: 'received', reference: '#1028', device: 'Camera', updatedAt: '' }}
      scopeToken="scope-A" activeShift connectivity={connectivity} onClear={onClear} onChanged={onChanged} />
  </I18nextProvider>)
  return { onClear, onChanged }
}

beforeEach(() => {
  vi.clearAllMocks()
  store.workspace.scopeToken = 'scope-A'
  store.workspace.lines = []
  store.workspace.syncState = 'synced'
  store.workspace.repair.version = 5
  store.workspace.capabilities = { read: true, update: true, cancel: true }
  store.loadWorkspace.mockResolvedValue(true)
  store.executeCommand.mockResolvedValue({ kind: 'applied', repairId: 'ticket' })
})
afterEach(cleanup)

it('views details without a write and continues on the same repair', async () => {
  const navigate = vi.fn()
  window.addEventListener('pos:navigate-view', navigate, { once: true })
  show()
  fireEvent.click(screen.getByRole('button', { name: 'View' }))
  expect(await screen.findByText('A broken screen')).toBeVisible()
  expect(store.executeCommand).not.toHaveBeenCalled()
  fireEvent.click(screen.getByRole('dialog').querySelector('button')!)
  expect(navigate.mock.calls[0][0].detail).toEqual({ view: 'repairs', repairId: 'ticket' })
})

it('requires a reason and confirmation before cancelling the selected ticket at its authorized version', async () => {
  const { onChanged, onClear } = show()
  fireEvent.click(await screen.findByRole('button', { name: 'Cancel' }))
  const submit = screen.getByRole('button', { name: 'Cancel ticket' })
  expect(submit).toBeDisabled()
  fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Customer request' } })
  expect(submit).toBeDisabled()
  fireEvent.click(screen.getByRole('checkbox'))
  fireEvent.click(submit)
  await waitFor(() => expect(onChanged).toHaveBeenCalledOnce())
  expect(onClear).toHaveBeenCalledOnce()
  expect(store.executeCommand).toHaveBeenCalledWith(expect.objectContaining({
    repairId: 'ticket', expectedVersion: 5,
    command: { command: 'transition_status', payload: { target_status: 'cancelled', reason: 'Customer request', remain_consumed: false } },
  }))
})

it('allows an internal correction offline but never offers offline cancellation', async () => {
  show('offline')
  fireEvent.click(await screen.findByRole('button', { name: 'Correct' }))
  expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull()
  fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Blue case' } })
  fireEvent.click(screen.getByRole('button', { name: en.repairs.actions.addNote }))
  await waitFor(() => expect(store.executeCommand).toHaveBeenCalledWith(expect.objectContaining({
    command: { command: 'add_note', payload: { note: 'Intake correction\nBlue case', visibility: 'internal' } },
  })))
})

it('hides mutations from read-only staff', async () => {
  store.workspace.capabilities = { read: true, update: false, cancel: false }
  show()
  fireEvent.click(screen.getByRole('button', { name: 'View' }))
  expect(await screen.findByText('A broken screen')).toBeVisible()
  expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull()
  expect(screen.queryByRole('button', { name: 'Correct' })).toBeNull()
})

it('rejects a workspace returned from a different scope', async () => {
  store.workspace.scopeToken = 'scope-B'
  show()
  fireEvent.click(screen.getByRole('button', { name: 'View' }))
  expect(await screen.findByRole('alert')).toBeVisible()
  expect(screen.queryByText('Alex')).toBeNull()
  expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull()
})

it('does not show customer details when staff read access was removed', async () => {
  store.workspace.capabilities.read = false
  show()
  fireEvent.click(screen.getByRole('button', { name: 'View' }))
  expect(await screen.findByRole('alert')).toBeVisible()
  expect(screen.queryByText('A broken screen')).toBeNull()
})

it.each(['newer', 'pending'])('defers actions on a %s workspace to the full repair', async state => {
  if (state === 'newer') store.workspace.repair.version++
  else store.workspace.syncState = 'queued'
  show()
  fireEvent.click(screen.getByRole('button', { name: 'View' }))
  expect(await screen.findByText('A broken screen')).toBeVisible()
  expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull()
  expect(screen.queryByRole('button', { name: 'Correct' })).toBeNull()
})

it('leaves cancellation with consumed parts to the full repair workspace', async () => {
  store.workspace.lines = [{ partState: 'consumed' }]
  show()
  await screen.findByRole('button', { name: 'Correct' })
  expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull()
  await waitFor(() => expect(screen.getByRole('button', { name: 'Continue' })).toBeVisible())
})

it('does not send a correction after the selected workspace loses permission', async () => {
  show()
  fireEvent.click(await screen.findByRole('button', { name: 'Correct' }))
  fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Blue case' } })
  store.workspace = { ...store.workspace, capabilities: { read: true, update: false, cancel: false } }
  fireEvent.click(screen.getByRole('button', { name: en.repairs.actions.addNote }))
  expect(store.executeCommand).not.toHaveBeenCalled()
  expect(await screen.findByRole('alert')).toBeVisible()
})
