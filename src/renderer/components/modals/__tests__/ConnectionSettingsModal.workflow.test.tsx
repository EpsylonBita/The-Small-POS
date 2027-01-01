import React from 'react'
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { updateBusinessAccount } from '../../BusinessAccountNotice'
import ConnectionSettingsModal from '../ConnectionSettingsModal'
import { useSeasonalTheme } from '../../../services/seasonalTheme'

const openExternalUrl = vi.hoisted(() => vi.fn())
vi.mock('../../../utils/external-url', () => ({ openExternalUrl }))
const mocks = vi.hoisted(() => {
  const bridge = {
    settings: { get: vi.fn(), getAdminUrl: vi.fn(), getLocal: vi.fn(), updateTerminalCredentials: vi.fn(), factoryReset: vi.fn(), getResetStatus: vi.fn().mockResolvedValue(null) },
    terminalConfig: { getFullConfig: vi.fn(), syncFromAdmin: vi.fn() },
    diagnostics: { getAbout: vi.fn() },
    sync: { clearAll: vi.fn(), clearAllOrders: vi.fn() },
    database: { clearOperationalData: vi.fn() },
    hardware: { scaleConnect: vi.fn(), scaleDisconnect: vi.fn() },
  }
  const efood = { available: false, efoodControllable: false, settings: { enabled: false, muted: false }, updateSettings: vi.fn() }
  return { translations: {} as Record<string, string>, bridge, efood, modules: [] as string[], terminalType: 'main', success: vi.fn(), error: vi.fn(), emit: vi.fn(), refreshHardware: vi.fn(), hardwareStatus: { scale: { connected: false } }, events: new Map<string, Set<(payload: any) => void>>() }
})
vi.mock('../../../../lib', () => ({
  getBridge: () => mocks.bridge,
  onEvent: (event: string, callback: (payload: any) => void) => {
    if (!mocks.events.has(event)) mocks.events.set(event, new Set())
    mocks.events.get(event)!.add(callback)
  },
  offEvent: (event: string, callback: (payload: any) => void) => mocks.events.get(event)?.delete(callback),
  emitCompatEvent: mocks.emit,
}))
vi.mock('react-hot-toast', () => ({ toast: { success: mocks.success, error: mocks.error } }))
vi.mock('react-i18next', async () => {
  const { default: en } = await import('../../../../locales/en.json')
  const t = (key: string, fallback?: any) => key === 'settings.database.factoryResetBlocked' ? fallback.defaultValue.replace('{{count}}', String(fallback.count)) : mocks.translations[key] ?? (key === 'modals.connectionSettings.unsyncedQueue'
    ? en.modals.connectionSettings.unsyncedQueue
    : key === 'modals.connectionSettings.networkError' ? en.modals.connectionSettings.networkError
    : typeof fallback === 'string' ? fallback : fallback?.defaultValue ?? key)
  return { useTranslation: () => ({ t }) }
})
vi.mock('../../../contexts/theme-context', () => ({ useTheme: () => ({ theme: 'dark', setTheme: vi.fn() }) }))
vi.mock('../../../contexts/i18n-context', () => ({ useI18n: () => ({ language: 'en', setLanguage: vi.fn() }) }))
vi.mock('../../../contexts/module-context', () => ({ useModules: () => ({ enabledModules: [], isModuleEnabled: (id: string) => mocks.modules.includes(id) }) }))
vi.mock('../../../hooks/useFeatures', () => ({ useFeatures: () => ({ features: {}, terminalType: mocks.terminalType, posOperatingMode: 'standalone' }) }))
vi.mock('../../../hooks/useHardwareManager', () => ({ useHardwareManager: () => ({ status: mocks.hardwareStatus, refresh: mocks.refreshHardware, loading: false, error: null }) }))
vi.mock('../../../hooks/usePrivilegedActionConfirmation', () => ({ usePrivilegedActionConfirmation: () => ({
  runWithPrivilegedConfirmation: ({ action }: { action: () => Promise<unknown> }) => action(),
  confirmationModal: null,
}) }))
vi.mock('../../../services/terminal-credentials', () => ({
  getCachedTerminalCredentials: () => ({ terminalId: 'register-1' }),
  refreshTerminalCredentialCache: async () => ({ terminalId: 'register-1' }),
  updateTerminalCredentialCache: vi.fn(),
}))
vi.mock('../../../utils/api-helpers', () => ({ posApiGet: vi.fn() }))
vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ isOpen, title, ariaLabel, header, children, footer }: any) => isOpen ? <div role="dialog" aria-label={title ?? ariaLabel}>{header}{children}{footer}</div> : null,
  POSGlassSwitch: ({ checked, onChange, ...props }: any) => <button type="button" role="switch" aria-checked={checked} onClick={() => onChange(!checked)} {...props} />,
}))
vi.mock('../../ui/ConfirmDialog', () => ({
  ConfirmDialog: ({ isOpen, title, message, details, onClose, onConfirm, confirmText, cancelText }: any) => isOpen
    ? <div role="dialog" aria-label={title}><p>{message}</p>{details}<button onClick={onClose}>{cancelText ?? 'Cancel'}</button><button onClick={onConfirm}>{confirmText ?? 'Confirm'}</button></div> : null,
}))
vi.mock('../PrinterSettingsModal', () => ({ default: () => null }))
vi.mock('../../peripherals/CashRegisterSection', () => ({ default: ({ setupIntent }: any) => <div data-testid="cash-register" data-setup-mode={setupIntent?.mode ?? ''} data-setup-token={setupIntent?.token ?? ''} /> }))
vi.mock('../../peripherals/CallerIdSection', () => ({ default: () => null }))
vi.mock('../../ecr/PaymentTerminalsSection', () => ({
  PaymentTerminalsSection: ({ embedded, onBack, onOpenCashRegisterSetup }: any) => (
    <div data-testid="card-machines" data-embedded={String(Boolean(embedded))} data-has-back={String(Boolean(onBack))}>
      <button type="button" onClick={onOpenCashRegisterSetup}>Set up the cash register</button>
    </div>
  ),
}))
vi.mock('../../../features/delivery-dispatch/DriverPhonesSettingsPane', () => ({
  default: ({ onModuleLost }: { onModuleLost: () => void }) => <button type="button" data-testid="driver-phones" onClick={onModuleLost}>module lost</button>,
}))
vi.mock('../../settings/WaiterDevicesSection', () => ({ WaiterDevicesSection: () => <div data-testid="waiter-devices" /> }))
vi.mock('../../settings/CafeLanSettings', () => ({ CafeLanSettings: ({ isMain }: { isMain: boolean }) => <div data-testid="cafe-lan" data-main={String(isMain)} /> }))
vi.mock('../../recovery/RecoveryPanel', () => ({ default: () => null }))
vi.mock('../../printing/PrintQueuePanel', () => ({ default: () => null }))
vi.mock('../../settings/SettingsRuntimePreferences', () => ({
  SettingsRuntimePreferences: ({ soundExtras }: { soundExtras?: React.ReactNode }) => <div data-testid="runtime-preferences">{soundExtras}</div>,
}))
vi.mock('../../../hooks/useEfoodPartner', () => ({ useEfoodPartner: () => mocks.efood }))
vi.mock('../../settings/PlatformNotificationSoundSettings', () => ({ PlatformNotificationSoundSettings: () => <div data-testid="platform-sound" /> }))


const pollingConfig = { terminal_id: 'register-1', admin_dashboard_url: 'https://admin.example.test', sync_health: 'polling' }
const statusCard = () => document.querySelector('[data-register-status-card]') as HTMLElement
const syncButton = () => document.querySelector('[data-register-sync-action]') as HTMLButtonElement
function emitConfig(config: typeof pollingConfig) {
  act(() => { mocks.events.get('terminal-config-updated')?.forEach(callback => callback(config)) })
}

beforeEach(() => {
  localStorage.clear()
  mocks.events.clear()
  mocks.translations = {}
  mocks.bridge.settings.getAdminUrl.mockResolvedValue(pollingConfig.admin_dashboard_url)
  mocks.bridge.settings.get.mockReset().mockResolvedValue(null)
  mocks.bridge.settings.getLocal.mockResolvedValue({})
  mocks.bridge.settings.updateTerminalCredentials.mockReset().mockResolvedValue({ success: true })
  mocks.bridge.terminalConfig.getFullConfig.mockResolvedValue(pollingConfig)
  mocks.bridge.terminalConfig.syncFromAdmin.mockResolvedValue({ success: true, data: { config: pollingConfig } })
  mocks.hardwareStatus = { scale: { connected: false } }
  mocks.modules = []
  mocks.terminalType = 'main'
  mocks.efood.efoodControllable = false
  mocks.efood.settings = { enabled: false, muted: false }
  mocks.efood.updateSettings.mockReset()
  mocks.refreshHardware.mockResolvedValue(undefined)
  mocks.bridge.hardware.scaleConnect.mockResolvedValue({ success: true })
  Object.defineProperty(HTMLElement.prototype, 'scrollTo', { configurable: true, value: vi.fn() })
})
afterEach(cleanup)

describe('ConnectionSettingsModal workflow', () => {
  it.each([
    ['Fix queue', mocks.bridge.sync.clearAll, 'UNSYNCED_QUEUE'],
    ['Delete all orders', mocks.bridge.sync.clearAllOrders, new Error('UNSYNCED_QUEUE')],
    ['Erase operational data', mocks.bridge.database.clearOperationalData, { code: 'UNSYNCED_QUEUE' }],
  ] as const)('explains why unsent money prevents %s', async (button, command, refusal) => {
    const message = 'Some payments have not reached the server. Sync before deleting any data.'
    mocks.translations['settings.database.unsentMoney'] = message
    command.mockRejectedValueOnce(refusal)
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} initialSection="recovery" />)
    fireEvent.click(await screen.findByText('Advanced reset tools'))
    fireEvent.click(screen.getByRole('button', { name: button }))
    if (button === 'Erase operational data') {
      const confirm = await screen.findByRole('dialog', { name: 'Clear Operational Data' })
      fireEvent.click(within(confirm).getByRole('button', { name: 'Clear' }))
    }
    await waitFor(() => expect(mocks.error).toHaveBeenCalledWith(message))
    expect(command).toHaveBeenCalledOnce()
  })

  it('stops on the first press with the unsent count and recovery steps, then allows a clean retry', async () => {
    mocks.bridge.settings.get.mockResolvedValue(4)
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    fireEvent.click(await screen.findByText('Backups & recovery'))
    fireEvent.click(await screen.findByText('Factory reset'))
    const notice = await screen.findByRole('alert')
    expect(notice).toHaveTextContent(/cannot reset.*internet.*wait.*4.*Health.*support/i)
    expect(notice).toHaveTextContent(/handover.*payments.*receipts.*Z report/i)
    expect(notice).toHaveTextContent(/support.*card terminal.*gift card.*do not charge again/i)
    expect(screen.queryByText('Continue')).toBeNull()
    expect(screen.queryByText('Final Confirmation')).toBeNull()
    expect(mocks.bridge.settings.factoryReset).not.toHaveBeenCalled()
    expect(mocks.bridge.settings.get).toHaveBeenCalledWith('local', 'factory_reset_unsent_count')
    mocks.bridge.settings.get.mockResolvedValue(0)
    fireEvent.click(screen.getByText('Factory reset'))
    fireEvent.click(await screen.findByText('Continue'))
    expect(await screen.findByRole('dialog', { name: 'Final Confirmation' })).toBeVisible()
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it.each([null, -1, '0', NaN, 1.5])('keeps reset closed when the entry count is unreadable (%s)', async (count) => {
    mocks.bridge.settings.get.mockResolvedValue(count)
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} initialSection="recovery" />)
    fireEvent.click(await screen.findByText('Factory reset'))
    expect(await screen.findByRole('alert')).toHaveTextContent(/cannot reset.*Health.*support/i)
    expect(screen.queryByText('Continue')).toBeNull()
    expect(mocks.bridge.settings.factoryReset).not.toHaveBeenCalled()
  })

  it('explains a refusal after confirmation without showing the native error or clearing the till', async () => {
    mocks.bridge.settings.get.mockResolvedValue(0)
    mocks.bridge.settings.factoryReset.mockRejectedValueOnce(new Error('UNSYNCED_QUEUE'))
    localStorage.setItem('activeShift', 'open')
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} initialSection="recovery" />)
    fireEvent.click(await screen.findByText('Factory reset'))
    fireEvent.click(await screen.findByText('Continue'))
    mocks.bridge.settings.get.mockResolvedValue(1)
    fireEvent.click(await screen.findByText('Reset'))
    expect(await screen.findByRole('alert')).toHaveTextContent(/cannot reset.*internet.*1.*Health/i)
    expect(screen.queryByRole('dialog', { name: 'Final Confirmation' })).toBeNull()
    expect(localStorage.getItem('activeShift')).toBe('open')
    expect(mocks.error).not.toHaveBeenCalledWith(expect.stringContaining('UNSYNCED_QUEUE'))
  })

  it('does not reopen confirmation if the last entry syncs just after a refusal', async () => {
    mocks.bridge.settings.get.mockResolvedValue(0)
    mocks.bridge.settings.factoryReset.mockRejectedValueOnce('UNSYNCED_QUEUE')
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} initialSection="recovery" />)
    fireEvent.click(await screen.findByText('Factory reset'))
    fireEvent.click(await screen.findByText('Continue'))
    fireEvent.click(await screen.findByText('Reset'))
    expect(await screen.findByRole('alert')).toHaveTextContent(/cannot reset.*Health/i)
    expect(screen.queryByText('Continue')).toBeNull()
    expect(screen.queryByRole('dialog', { name: 'Final Confirmation' })).toBeNull()
  })

  it('does not expose a failed local count read', async () => {
    mocks.bridge.settings.get.mockImplementation(async (_category: string, key: string) => {
      if (key === 'factory_reset_unsent_count') throw new Error('UNSYNCED_QUEUE')
      return null
    })
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} initialSection="recovery" />)
    fireEvent.click(await screen.findByText('Factory reset'))
    expect(await screen.findByRole('alert')).toHaveTextContent(/cannot reset.*Health.*support/i)
    expect(screen.queryByText(/UNSYNCED_QUEUE/)).toBeNull()
    expect(screen.queryByText('Continue')).toBeNull()
  })

  it('shows the account notice in Status and removes it after an accepted request', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    const change = (state: string | null) => act(() => updateBusinessAccount(state))
    change('inactive')
    expect(screen.queryByText('settings.businessAccountInactive')).toBeVisible()
    change('closed')
    expect(screen.getByText('settings.businessAccountClosed')).toBeVisible()
    change(null)
    expect(screen.queryByText(/settings.businessAccount/)).toBeNull()
  })

  it('opens legal pages through the system browser and leaves plain text offline', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    for (const [name, path] of [['Privacy policy', 'privacy'], ['Terms of use', 'terms']]) {
      fireEvent.click(await screen.findByRole('button', { name }))
      expect(openExternalUrl).toHaveBeenCalledWith('https://www.the-small.ai/' + path)
    }
    act(() => { window.dispatchEvent(new Event('offline')) })
    expect(screen.queryByRole('button', { name: 'Privacy policy' })).toBeNull()
    expect(screen.getByText('Privacy policy')).toBeInTheDocument()
    expect(screen.getByText('Terms of use')).toBeInTheDocument()
    act(() => { window.dispatchEvent(new Event('online')) })
    expect(screen.getByRole('button', { name: 'Terms of use' })).toBeInTheDocument()
  })

  const validCode = btoa(JSON.stringify({ key: 'fixture-api-key', url: 'https://admin.example.test', tid: 'register-2' }))

  async function saveConnection() {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.change(screen.getByLabelText('Connection Code'), { target: { value: validCode } })
    fireEvent.click(screen.getByRole('button', { name: 'modals.connectionSettings.save' }))
  }

  it.each([
    'UNSYNCED_QUEUE',
    new Error('UNSYNCED_QUEUE'),
    { message: 'UNSYNCED_QUEUE' },
    { code: 'UNSYNCED_QUEUE', message: 'Rebind refused' },
  ])('explains unsent money instead of a network error or raw code for %j', async (error) => {
    mocks.bridge.settings.updateTerminalCredentials.mockRejectedValue(error)
    localStorage.setItem('activeShift', 'existing-shift')
    localStorage.setItem('staff', 'existing-staff')
    await saveConnection()
    const message = 'This till still has money that was not sent to the server. Sync first, then connect it to the other store.'
    await waitFor(() => expect(mocks.error).toHaveBeenCalledWith(message))
    expect(mocks.error).not.toHaveBeenCalledWith(expect.stringContaining('UNSYNCED_QUEUE'))
    expect(mocks.error).not.toHaveBeenCalledWith('Network error')
    expect(mocks.bridge.terminalConfig.syncFromAdmin).not.toHaveBeenCalled()
    expect(mocks.success).not.toHaveBeenCalled()
    expect(localStorage.getItem('activeShift')).toBe('existing-shift')
    expect(localStorage.getItem('staff')).toBe('existing-staff')
  })

  it.each([
    ['Failed to fetch', 'Network error'],
    [new Error('Network is unavailable'), 'Network is unavailable'],
  ])('preserves a real connection network error: %j', async (error, message) => {
    mocks.bridge.settings.updateTerminalCredentials.mockRejectedValue(error)
    await saveConnection()
    await waitFor(() => expect(mocks.error).toHaveBeenCalledWith(message))
    expect(mocks.bridge.terminalConfig.syncFromAdmin).not.toHaveBeenCalled()
    expect(mocks.success).not.toHaveBeenCalled()
  })

  it.each(['Sync now', 'Save connection', 'Refresh after saving'])('explains a refusal during %s without showing the native code', async action => {
    const message = 'Couldn’t confirm the connection. Check the connection code.'
    mocks.translations['system.remoteAuthPausedRefreshFailed'] = message
    if (action === 'Save connection') {
      mocks.bridge.settings.updateTerminalCredentials.mockRejectedValueOnce('terminal_auth_paused')
    } else {
      mocks.bridge.terminalConfig.syncFromAdmin.mockResolvedValueOnce({ success: false, errorCode: 'terminal_auth_paused' })
    }
    if (action === 'Sync now') {
      render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
      await within(statusCard()).findByText('Settings are up to date')
      fireEvent.click(syncButton())
    } else {
      await saveConnection()
    }
    await waitFor(() => expect(mocks.error).toHaveBeenCalledOnce())
    expect(mocks.error).toHaveBeenCalledWith(message)
    expect(mocks.success).not.toHaveBeenCalled()
    expect(mocks.bridge.terminalConfig.syncFromAdmin).toHaveBeenCalledTimes(action === 'Save connection' ? 0 : 1)
  })

  it('reads the local configuration on open without starting admin sync and shows healthy polling', async () => {
    const onClose = vi.fn()
    render(<ConnectionSettingsModal isOpen onClose={onClose} />)
    await within(statusCard()).findByText('Settings are up to date')
    expect(statusCard().querySelector('.pos-status--ok')).not.toBeNull()
    expect(mocks.bridge.terminalConfig.getFullConfig).toHaveBeenCalledOnce()
    expect(mocks.bridge.terminalConfig.syncFromAdmin).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: 'Close' }))
    expect(onClose).toHaveBeenCalledOnce()
    expect(screen.queryByRole('dialog', { name: 'Unsaved device changes' })).not.toBeInTheDocument()
  })

  it('disables repeated manual sync while pending and exposes a failure envelope without success', async () => {
    let resolveSync!: (result: unknown) => void
    mocks.bridge.terminalConfig.syncFromAdmin.mockReturnValueOnce(new Promise(resolve => { resolveSync = resolve }))
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(syncButton())
    expect(syncButton()).toBeDisabled()
    fireEvent.click(syncButton())
    expect(mocks.bridge.terminalConfig.syncFromAdmin).toHaveBeenCalledOnce()
    await act(async () => { resolveSync({ success: false, error: 'Admin unavailable' }) })
    await waitFor(() => expect(mocks.error).toHaveBeenCalledWith('Admin unavailable'))
    expect(mocks.success).not.toHaveBeenCalled()
    expect(mocks.emit).not.toHaveBeenCalled()
    expect(syncButton()).toBeEnabled()
  })

  it('asks once what the store has bought when a person presses Sync now', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    expect(mocks.emit).not.toHaveBeenCalled()
    fireEvent.click(syncButton())
    await waitFor(() => expect(mocks.success).toHaveBeenCalled())
    expect(mocks.emit.mock.calls).toEqual([['modules:refresh-needed', { reason: 'manual' }]])
  })

  it('updates the status card from terminal-config-updated and unsubscribes when closed', async () => {
    const { rerender } = render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    emitConfig({ ...pollingConfig, sync_health: 'disconnected' })
    expect(within(statusCard()).queryByText('Settings are up to date')).not.toBeInTheDocument()
    expect(statusCard().querySelector('.pos-status--ok')).toBeNull()
    emitConfig(pollingConfig)
    expect(within(statusCard()).getByText('Settings are up to date')).toBeVisible()
    expect(mocks.bridge.terminalConfig.syncFromAdmin).not.toHaveBeenCalled()
    rerender(<ConnectionSettingsModal isOpen={false} onClose={vi.fn()} />)
    expect(mocks.events.get('terminal-config-updated')?.size).toBe(0)
  })

  it('delegates Screen & Sound to runtime preferences and shows the actual session rules under PIN & Lock', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(screen.getByRole('button', { name: 'Display & sound' }))
    expect(screen.getByTestId('runtime-preferences')).toBeVisible()
    expect(screen.getByRole('radio', { name: /Automatic \(day \/ night\)/i })).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: /PIN.*Lock/i }))
    expect(screen.getByText(/30-minute inactivity limit.*2 hours/i)).toBeVisible()
    expect(screen.getByText(/Custom auto-lock timing is not available/i)).toBeVisible()
    expect(document.querySelector('[data-session-timeout-card] input')).toBeNull()
  })

  it('offers the Christmas ornament under Display & sound and disabling it ends the scene', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    const search = screen.getByRole('searchbox', { name: 'Find a setting' })
    fireEvent.change(search, { target: { value: 'christmas' } })
    fireEvent.keyDown(search, { key: 'Enter' })
    const panel = screen.getByTestId('settings-seasonal-themes')
    const toggle = within(panel).getByRole('switch', { name: 'Christmas' })
    expect(toggle).not.toBeChecked()
    fireEvent.click(toggle)
    expect(toggle).toBeChecked()
    expect(useSeasonalTheme.getState().christmasActive).toBe(false)
    act(() => useSeasonalTheme.getState().toggleChristmas())
    expect(useSeasonalTheme.getState().christmasActive).toBe(true)
    fireEvent.click(toggle)
    expect(toggle).not.toBeChecked()
    expect(useSeasonalTheme.getState().christmasActive).toBe(false)
    localStorage.removeItem('pos-seasonal-theme-christmas')
  })

  it('refreshes hardware status after connecting and prevents repeated pending actions', async () => {
    mocks.bridge.settings.getLocal.mockResolvedValue({ scale: { enabled: true, port: 'COM7', baud_rate: 9600, protocol: 'generic' } })
    let resolveConnect!: (result: unknown) => void
    mocks.bridge.hardware.scaleConnect.mockReturnValueOnce(new Promise(resolve => { resolveConnect = resolve }))
    const onClose = vi.fn()
    render(<ConnectionSettingsModal isOpen onClose={onClose} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(screen.getByRole('button', { name: 'Scale, display, scanner' }))
    const connect = screen.getByRole('button', { name: 'Connect' })
    mocks.refreshHardware.mockImplementationOnce(async () => { mocks.hardwareStatus = { scale: { connected: true } } })
    fireEvent.click(connect)
    expect(connect).toBeDisabled()
    fireEvent.click(connect)
    expect(mocks.bridge.hardware.scaleConnect).toHaveBeenCalledOnce()
    expect(mocks.bridge.hardware.scaleConnect).toHaveBeenCalledWith({ port: 'COM7', baud: 9600, protocol: 'generic' })
    fireEvent.click(screen.getByRole('button', { name: 'Close' }))
    expect(onClose).not.toHaveBeenCalled()
    await act(async () => { resolveConnect({ success: true }) })
    await waitFor(() => expect(mocks.refreshHardware).toHaveBeenCalled())
    expect(await screen.findByRole('button', { name: 'Disconnect' })).toBeEnabled()
  })

  it('shows a rejected hardware result without claiming a successful connection', async () => {
    mocks.bridge.settings.getLocal.mockResolvedValue({ scale: { enabled: true, port: 'COM7' } })
    mocks.bridge.hardware.scaleConnect.mockResolvedValueOnce({ success: false, error: 'COM7 is unavailable' })
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(screen.getByRole('button', { name: 'Scale, display, scanner' }))
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))
    await waitFor(() => expect(mocks.error).toHaveBeenCalledWith('Action failed'))
    expect(mocks.success).not.toHaveBeenCalled()
    expect(mocks.refreshHardware).toHaveBeenCalled()
    expect(screen.getByRole('button', { name: 'Connect' })).toBeEnabled()
    expect(screen.queryByRole('button', { name: 'Disconnect' })).not.toBeInTheDocument()
  })

  it('connects in one step: a changed port is saved before the device connects, and detected ports are suggested', async () => {
    mocks.bridge.settings.getLocal.mockResolvedValue({ scale: { enabled: true, port: 'COM7', baud_rate: 9600, protocol: 'generic' } })
    const calls: string[] = []
    ;(mocks.bridge.settings as any).updateLocal = vi.fn(async (request: { settingType: string }) => {
      calls.push(`save:${request.settingType}`)
      return { success: true }
    })
    ;(mocks.bridge.hardware as any).listSerialPorts = vi.fn(async () => [{ name: 'COM3' }, { name: 'COM9' }])
    mocks.bridge.hardware.scaleConnect.mockImplementationOnce(async (params: { port: string }) => {
      calls.push(`connect:${params.port}`)
      return { success: true }
    })
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(screen.getByRole('button', { name: 'Scale, display, scanner' }))
    // The test translator does not interpolate; the suggestions themselves are the datalist options.
    expect(await screen.findAllByText(/Found on this computer/)).not.toHaveLength(0)
    expect([...document.querySelectorAll('#settings-serial-port-options option')].map(option => option.getAttribute('value')))
      .toEqual(['COM3', 'COM9'])
    expect(screen.getByDisplayValue('COM7')).toHaveAttribute('list', 'settings-serial-port-options')
    fireEvent.change(screen.getByDisplayValue('COM7'), { target: { value: 'COM9' } })
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))
    await waitFor(() => expect(calls).toContain('connect:COM9'))
    expect(calls.indexOf('save:scale')).toBeGreaterThanOrEqual(0)
    expect(calls.indexOf('save:scale')).toBeLessThan(calls.indexOf('connect:COM9'))
    expect(screen.queryByText('Unsaved device changes')).not.toBeInTheDocument()
    delete (mocks.bridge.settings as any).updateLocal
    delete (mocks.bridge.hardware as any).listSerialPorts
  })

  it('keeps the typed port during discovery and offers the device name without auto-connecting', async () => {
    mocks.bridge.settings.getLocal.mockResolvedValue({ scale: { enabled: true, port: 'COM7' } })
    const listSerialPorts = vi.fn().mockRejectedValueOnce(new Error('No adapter')).mockResolvedValueOnce({
      ports: [{ name: 'COM9', product: 'Bench scale', serialNumber: 'private-serial' }, { name: 'COM9' }, 'COM6'],
    })
    const hardware = mocks.bridge.hardware as typeof mocks.bridge.hardware & { listSerialPorts?: typeof listSerialPorts }
    hardware.listSerialPorts = listSerialPorts
    try {
      render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
      await within(statusCard()).findByText('Settings are up to date')
      fireEvent.click(screen.getByRole('button', { name: 'Scale, display, scanner' }))
      expect(await screen.findByText(/No ports found/)).toBeVisible()
      const port = screen.getByDisplayValue('COM7')
      fireEvent.change(port, { target: { value: 'COM8' } })
      fireEvent.click(screen.getByRole('button', { name: 'Search again' }))
      const choice = await screen.findByRole('button', { name: /COM9.*Bench scale/ })
      expect(screen.queryByText('private-serial')).not.toBeInTheDocument()
      expect(screen.getByRole('button', { name: 'COM6' })).toBeEnabled()
      expect(port).toHaveValue('COM8')
      fireEvent.click(choice)
      expect(choice).toHaveAttribute('aria-pressed', 'true')
      expect(port).toHaveValue('COM9')
      expect(screen.getByText('Connecting saves all device changes.')).toBeVisible()
      expect(mocks.bridge.hardware.scaleConnect).not.toHaveBeenCalled()
      fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
      expect(port).toHaveValue('COM7')
      expect(choice).toHaveAttribute('aria-pressed', 'false')
    } finally {
      delete hardware.listSerialPorts
    }
  })

  it('shows only relevant inputs for a display and hides technician fields until requested', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(screen.getByRole('button', { name: 'Scale, display, scanner' }))
    expect(screen.queryByRole('radiogroup')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('switch', { name: 'Customer Display' }))
    expect(await screen.findByDisplayValue('COM4')).toBeVisible()
    fireEvent.click(screen.getByRole('radio', { name: 'Network (IP address)' }))
    expect(screen.queryByRole('combobox')).not.toBeInTheDocument()
    const ip = screen.getByLabelText('IP address of the display')
    expect(ip).toHaveAccessibleDescription(/network settings/)
    expect(ip).toHaveValue('')
    expect(screen.getByRole('button', { name: 'Connect' })).toBeDisabled()
    fireEvent.change(ip, { target: { value: '192.0.2.25' } })
    expect(screen.getByRole('button', { name: 'Connect' })).toBeEnabled()
    expect(screen.queryByLabelText('TCP Port')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Settings for technicians' }))
    expect(screen.getByLabelText('TCP Port')).toHaveValue(9100)
    fireEvent.click(screen.getByRole('radio', { name: 'Cable (COM port)' }))
    expect(screen.queryByLabelText('TCP Port')).not.toBeInTheDocument()
    expect(screen.getByLabelText('Baud Rate')).toHaveValue('9600')
    expect(screen.getByDisplayValue('COM4')).toBeVisible()
    fireEvent.click(screen.getByRole('radio', { name: 'Network (IP address)' }))
    expect(screen.getByLabelText('IP address of the display')).toHaveValue('192.0.2.25')
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
    fireEvent.click(screen.getByRole('switch', { name: 'Customer Display' }))
    fireEvent.click(screen.getByRole('radio', { name: 'Network (IP address)' }))
    expect(screen.getByLabelText('IP address of the display')).toHaveValue('')
  })

  it('distinguishes keyboard input from a serial scanner or an NFC connection', async () => {
    Object.assign(mocks.hardwareStatus, { loyaltyReader: { connected: true } })
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(screen.getByRole('button', { name: 'Scale, display, scanner' }))
    expect(await screen.findByText(/If scanning already types the code/)).toBeVisible()
    expect(screen.getByText(/NFC connection is not checked/)).toBeVisible()
    expect(screen.queryByText('Connected')).not.toBeInTheDocument()
    expect(screen.queryByDisplayValue('COM2')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('switch', { name: 'Serial Barcode Scanner' }))
    expect(screen.getByDisplayValue('COM2')).toBeVisible()
    expect(screen.getByRole('button', { name: 'Start' })).toBeEnabled()
    expect(screen.queryByLabelText('Baud Rate')).not.toBeInTheDocument()
  })

  it('retains unsaved device changes until the operator explicitly discards them', async () => {
    mocks.bridge.settings.getLocal.mockResolvedValue({ scale: { enabled: true, port: 'COM7' } })
    const onClose = vi.fn()
    render(<ConnectionSettingsModal isOpen onClose={onClose} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(screen.getByRole('button', { name: 'Scale, display, scanner' }))
    fireEvent.change(screen.getByDisplayValue('COM7'), { target: { value: 'COM9' } })
    fireEvent.click(screen.getByRole('button', { name: 'Close' }))
    expect(screen.getByRole('dialog', { name: 'Unsaved device changes' })).toBeVisible()
    expect(onClose).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: 'Keep editing' }))
    expect(screen.queryByRole('dialog', { name: 'Unsaved device changes' })).not.toBeInTheDocument()
    expect(screen.getByDisplayValue('COM9')).toBeVisible()
    expect(onClose).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: 'Close' }))
    fireEvent.click(screen.getByRole('button', { name: 'Discard changes' }))
    expect(onClose).toHaveBeenCalledOnce()
    expect(mocks.bridge.hardware.scaleConnect).not.toHaveBeenCalled()
  })
})

// UI audit wave 7B (founder-approved 30/10/2026): nine sections, Status & connection, moved sound and LAN.
describe('ConnectionSettingsModal shell (wave 7B)', () => {
  const railLabels = () => Array.from(document.querySelectorAll('nav .pos-rail-item')).map(item => item.textContent?.trim())
  const paneTitle = () => document.querySelector('.pos-pane-title')?.textContent

  it('finds an accented Greek section with unaccented text and opens it on Enter', async () => {
    const label = 'Ζυγαριά, οθόνη, σαρωτής'
    mocks.translations['settings.settingsHub.nav.hardware'] = label
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    const search = screen.getByRole('searchbox', { name: 'Find a setting' })
    fireEvent.change(search, { target: { value: 'οθονη σαρωτησ' } })
    expect(railLabels()).toEqual([label])
    expect(paneTitle()).toBe('Status & connection')
    fireEvent.keyDown(search, { key: 'Enter' })
    expect(await screen.findByRole('switch', { name: 'Customer Display' })).toBeVisible()
    expect(paneTitle()).toBe(label)
    expect(search).toHaveValue('')
    expect(railLabels()).toContain('Status & connection')
  })

  it('opens on Status & connection with nine plain rail rows and one Sync now', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    expect(railLabels()).toEqual([
      'Status & connection', 'Platforms',
      'Printers & receipts', 'Cards & cash register', 'Scale, display, scanner', 'Waiter phones',
      'Display & sound', 'PIN & lock', 'Backups & recovery',
    ])
    expect(paneTitle()).toBe('Status & connection')
    expect(screen.getAllByRole('button', { name: 'Sync now' })).toHaveLength(1)
    expect(screen.getByLabelText('Connection Code')).toBeVisible()
    expect(document.querySelector('[aria-current="page"]')?.textContent).toBe('Status & connection')
  })

  it.each([
    ['recovery', 'Backups & recovery'],
    ['printing', 'Printers & receipts'],
    ['connection', 'Status & connection'],
    ['about', 'Status & connection'],
  ] as const)('opens the new place of the %s deep link', async (link, title) => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} initialSection={link} />)
    await waitFor(() => expect(paneTitle()).toBe(title))
    expect(document.querySelector('[aria-current="page"]')?.textContent).toBe(title)
  })

  it('focuses the connection code on each auth request without overwriting the draft', async () => {
    const props = { isOpen: true, onClose: vi.fn(), initialSection: 'connection' as const }
    const { rerender } = render(<ConnectionSettingsModal {...props} connectionRequest={1} />)
    const input = screen.getByLabelText('Connection Code')
    const scrollIntoView = vi.fn()
    Object.defineProperty(input, 'scrollIntoView', { configurable: true, value: scrollIntoView })
    await waitFor(() => expect(input).toHaveFocus())
    expect(scrollIntoView).toHaveBeenCalledWith({ block: 'center' })
    fireEvent.change(input, { target: { value: 'draft' } })
    input.blur()
    rerender(<ConnectionSettingsModal {...props} connectionRequest={2} />)
    await waitFor(() => expect(input).toHaveFocus())
    expect(input).toHaveValue('draft')
    expect(mocks.bridge.settings.updateTerminalCredentials).not.toHaveBeenCalled()
  })

  it('puts the efood mute with the other sounds, only when efood can be managed here', async () => {
    mocks.efood.efoodControllable = true
    const { unmount } = render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    fireEvent.click(screen.getByRole('button', { name: 'Display & sound' }))
    expect(screen.getByTestId('platform-sound')).toBeVisible()
    const mute = screen.getByRole('switch', { name: 'Mute efood sounds' })
    expect(mute).toHaveAttribute('aria-checked', 'false')
    fireEvent.click(mute)
    expect(mocks.efood.updateSettings).toHaveBeenCalledWith({ muted: true })
    unmount()

    mocks.efood.efoodControllable = false
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    fireEvent.click(screen.getByRole('button', { name: 'Display & sound' }))
    expect(screen.getByTestId('platform-sound')).toBeVisible()
    expect(screen.queryByRole('switch', { name: 'Mute efood sounds' })).not.toBeInTheDocument()
  })

  it('shows card machines and the cash register together; the register jump stays in the section (wave 7Δ)', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    fireEvent.click(screen.getByRole('button', { name: 'Scale, display, scanner' }))
    expect(screen.queryByTestId('cash-register')).not.toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Cards & cash register' }))
    expect(paneTitle()).toBe('Cards & cash register')
    const cards = screen.getByTestId('card-machines')
    expect(cards).toHaveAttribute('data-embedded', 'true')
    expect(cards).toHaveAttribute('data-has-back', 'false')
    const register = screen.getByTestId('cash-register')
    expect(register).toHaveAttribute('data-setup-mode', '')
    // Card machines first, then the register, in the same pane.
    expect(cards.compareDocumentPosition(register) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()

    fireEvent.click(screen.getByRole('button', { name: 'Set up the cash register' }))
    expect(paneTitle()).toBe('Cards & cash register')
    expect(screen.getByTestId('card-machines')).toBeVisible()
    expect(screen.getByTestId('cash-register')).toHaveAttribute('data-setup-mode', 'rbs_network')
    const firstToken = screen.getByTestId('cash-register').getAttribute('data-setup-token')
    await new Promise(resolve => setTimeout(resolve, 2))
    fireEvent.click(screen.getByRole('button', { name: 'Set up the cash register' }))
    expect(screen.getByTestId('cash-register').getAttribute('data-setup-token')).not.toBe(firstToken)

    // Leaving the section drops the request, so coming back does not reopen the register form.
    fireEvent.click(screen.getByRole('button', { name: 'Display & sound' }))
    fireEvent.click(screen.getByRole('button', { name: 'Cards & cash register' }))
    expect(screen.getByTestId('cash-register')).toHaveAttribute('data-setup-mode', '')
  })

  // 25/11/2026: before the first health check had answered, this row read "the check did not
  // complete" in the warning colour.
  it('shows the till health row as a check in progress until the first check has answered', async () => {
    const { rerender } = render(<ConnectionSettingsModal isOpen onClose={vi.fn()} tillHealthState="loading" onOpenTillHealth={vi.fn()} />)
    const row = await screen.findByText('tillHealth.states.loading.title')
    expect(row).toHaveAttribute('data-health-tone', 'neutral')
    expect(screen.queryByText('tillHealth.states.stale.title')).not.toBeInTheDocument()

    rerender(<ConnectionSettingsModal isOpen onClose={vi.fn()} tillHealthState="stale" onOpenTillHealth={vi.fn()} />)
    expect(screen.getByText('tillHealth.states.stale.title')).toHaveAttribute('data-health-tone', 'warn')
  })

  it('shows LAN pairing with the waiter phones, not under Status & connection', async () => {
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    expect(screen.queryByTestId('cafe-lan')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Waiter phones' }))
    expect(screen.getByTestId('waiter-devices')).toBeVisible()
    expect(screen.getByTestId('cafe-lan')).toHaveAttribute('data-main', 'true')
  })

  // Founder, 06/12/2026: «Στις Ρυθμίσεις» — the dispatch switch lives next to the waiter phones.
  it('lists driver phones right after the waiter phones when the store has Delivery Dispatch', async () => {
    mocks.modules = ['delivery_dispatch']
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await within(statusCard()).findByText('Settings are up to date')
    const labels = railLabels()
    expect(labels.indexOf('Driver phones')).toBe(labels.indexOf('Waiter phones') + 1)
    fireEvent.click(screen.getByRole('button', { name: 'Driver phones' }))
    expect(paneTitle()).toBe('Driver phones')
    expect(document.querySelector('.pos-pane-intro')?.textContent).toBe("Turn the function on or off and connect your drivers' phones")
    expect(await screen.findByTestId('driver-phones')).toBeVisible()

    // The server says the module is gone: Settings goes back to Status & connection.
    fireEvent.click(screen.getByTestId('driver-phones'))
    expect(paneTitle()).toBe('Status & connection')
  })

  it('leaves driver phones when the store loses Delivery Dispatch while the section is open', async () => {
    mocks.modules = ['delivery_dispatch']
    const { rerender } = render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    fireEvent.click(screen.getByRole('button', { name: 'Driver phones' }))
    expect(await screen.findByTestId('driver-phones')).toBeVisible()
    mocks.modules = []
    rerender(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await waitFor(() => expect(paneTitle()).toBe('Status & connection'))
    expect(railLabels()).not.toContain('Driver phones')
  })

  it.each([
    ['a main till without Delivery Dispatch', 'main', []],
    ['another till of a store with Delivery Dispatch', 'mobile_waiter', ['delivery_dispatch']],
  ] as const)('does not list driver phones on %s', async (_name, terminalType, modules) => {
    mocks.terminalType = terminalType
    mocks.modules = [...modules]
    render(<ConnectionSettingsModal isOpen onClose={vi.fn()} />)
    await waitFor(() => expect(railLabels()).toContain('Status & connection'))
    expect(railLabels()).not.toContain('Driver phones')
  })
})
