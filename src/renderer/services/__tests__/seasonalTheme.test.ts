import { afterEach, describe, expect, it, vi } from 'vitest'

const key = 'pos-seasonal-theme-christmas'

afterEach(() => {
  vi.restoreAllMocks()
  localStorage.removeItem(key)
  vi.resetModules()
})

describe('seasonal theme availability and activation', () => {
  it('requires opt-in followed by an ornament press, and saves only availability across restarts', async () => {
    const { useSeasonalTheme: theme, resetSeasonalSession } = await import('../seasonalTheme')
    theme.getState().toggleChristmas()
    expect(theme.getState()).toMatchObject({ christmasEnabled: false, christmasActive: false })
    theme.getState().setChristmasEnabled(true)
    expect(theme.getState().christmasActive).toBe(false)
    theme.getState().toggleChristmas()
    expect(theme.getState().christmasActive).toBe(true)
    resetSeasonalSession()
    expect(theme.getState()).toMatchObject({ christmasEnabled: true, christmasActive: false })
    theme.getState().toggleChristmas()
    vi.resetModules()
    const { useSeasonalTheme: restarted } = await import('../seasonalTheme')
    expect(restarted.getState()).toMatchObject({ christmasEnabled: true, christmasActive: false })
    restarted.getState().toggleChristmas()
    restarted.getState().setChristmasEnabled(false)
    expect(restarted.getState()).toMatchObject({ christmasEnabled: false, christmasActive: false })
    expect(localStorage.getItem(key)).toBe('false')
  })

  it('defaults off when storage is unavailable and still allows session-only changes', async () => {
    vi.spyOn(Storage.prototype, 'getItem').mockImplementation(() => { throw new Error('unavailable') })
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => { throw new Error('unavailable') })
    const { useSeasonalTheme: theme } = await import('../seasonalTheme')
    expect(theme.getState()).toMatchObject({ christmasEnabled: false, christmasActive: false })
    theme.getState().setChristmasEnabled(true)
    theme.getState().toggleChristmas()
    expect(theme.getState()).toMatchObject({ storageUnavailable: true, christmasActive: true })
    theme.getState().setChristmasEnabled(false)
    expect(theme.getState().christmasActive).toBe(false)
  })
})
