import { create } from 'zustand'

// Only the availability of the ornament belongs to the local till.
// A fresh renderer always waits for a press before starting a scene or sound.
const christmasKey = 'pos-seasonal-theme-christmas'

function readChristmasEnabled(): boolean {
  try {
    return window.localStorage.getItem(christmasKey) === 'true'
  } catch {
    return false
  }
}

interface SeasonalThemeState {
  christmasEnabled: boolean
  christmasActive: boolean
  storageUnavailable: boolean
  setChristmasEnabled: (enabled: boolean) => void
  toggleChristmas: () => void
}

export const useSeasonalTheme = create<SeasonalThemeState>((set, get) => ({
  christmasEnabled: readChristmasEnabled(),
  christmasActive: false,
  storageUnavailable: false,
  setChristmasEnabled(enabled) {
    let storageUnavailable = false
    try {
      window.localStorage.setItem(christmasKey, String(enabled))
    } catch {
      // The switch still works in a restricted WebView for this session.
      storageUnavailable = true
    }
    set({
      christmasEnabled: enabled,
      christmasActive: enabled && get().christmasActive,
      storageUnavailable,
    })
  },
  toggleChristmas() {
    if (get().christmasEnabled) set(state => ({ christmasActive: !state.christmasActive }))
  },
}))

export function resetSeasonalSession(): void {
  if (useSeasonalTheme.getState().christmasActive) useSeasonalTheme.setState({ christmasActive: false })
}
