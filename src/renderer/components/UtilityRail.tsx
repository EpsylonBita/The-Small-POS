import React, { useEffect, useState } from 'react';
import { createPortal } from 'react-dom';
import '../styles/workspace-glass.css';
import './seasonal/ornament.css';
import { ErrorBoundary } from './error/ErrorBoundary';
import { resetSeasonalSession, useSeasonalTheme } from '../services/seasonalTheme';
import { Moon, Sun } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { useTheme } from '../contexts/theme-context';
import { SyncStatusIndicator } from './SyncStatusIndicator';
import { useCashierOperationsLocked } from '../contexts/cashier-gate-context';

const ChristmasScene = React.lazy(() => import('./seasonal/ChristmasScene'));

export const UTILITY_RAIL_EXPENSES_SLOT_ID = 'pos-utility-rail-expenses';
export const UTILITY_RAIL_CALLS_SLOT_ID = 'pos-utility-rail-calls';

// Expenses and calls portal in only when available. Health remains reachable on a locked till.
export const UtilityRail = ({ onHealthState }: { onHealthState?: React.ComponentProps<typeof SyncStatusIndicator>['onHealthState'] }) => {
  const { t } = useTranslation();
  const { resolvedTheme, setTheme } = useTheme();
  const isDark = resolvedTheme === 'dark';
  const { christmasEnabled, christmasActive, toggleChristmas } = useSeasonalTheme();
  const label = christmasActive
    ? t('seasonalThemes.christmas.deactivate')
    : t('seasonalThemes.christmas.activate');
  // This rail lives for the signed-in session, even when switching pages.
  useEffect(() => resetSeasonalSession, []);
  return (<>
    {christmasActive && (
      <ErrorBoundary fallback={() => null} onError={resetSeasonalSession}>
        <React.Suspense fallback={null}>
          <ChristmasScene day={!isDark} />
        </React.Suspense>
      </ErrorBoundary>
    )}
    <div
      data-utility-rail
      data-cashier-recovery="true"
      data-theme={resolvedTheme}
      className="pos-utility-rail pointer-events-none fixed top-1/2 z-50 -translate-y-1/2"
    >
      {christmasEnabled && (
        <button
          className="winter-toggle"
          type="button"
          aria-label={label}
          aria-pressed={christmasActive}
          onClick={toggleChristmas}
        >
          <span aria-hidden="true" />
        </button>
      )}
      <div className="pos-utility-glass pointer-events-auto flex flex-col items-center">
        {/* Founder 23/11: a till that records its calls gets a phone button for the «Πρόσφατες κλήσεις»
            list, above the three fixed places. The slot stays empty on every other till. */}
        <div id={UTILITY_RAIL_CALLS_SLOT_ID} className="contents" />
        {/* Founder 31/10: expenses on top, the heart in the middle, the theme below. The expenses
            button comes from the main layout, which owns the expenses window. */}
        <div id={UTILITY_RAIL_EXPENSES_SLOT_ID} className="contents" />
        <SyncStatusIndicator layout="rail" onHealthState={onHealthState} />
        <button
          type="button"
          data-utility-rail-theme
          onClick={() => setTheme(isDark ? 'light' : 'dark')}
          className={`flex h-12 w-12 items-center justify-center rounded-xl transition-transform focus:outline-hidden active:scale-95 ${isDark ? 'text-zinc-400' : 'text-black'}`}
          aria-label={isDark ? t('theme.switchToLight') : t('theme.switchToDark')}
        >
          {isDark ? <Sun className="h-5 w-5" aria-hidden="true" /> : <Moon className="h-5 w-5" aria-hidden="true" />}
        </button>
      </div>
    </div>
  </>);
};

/** Places a button in one of the rail's slots. The rail is a recovery root so Health stays
 * reachable on a locked till; a slot's button opens an operation, so it leaves the rail while
 * the cashier gate is locked. */
const UtilityRailSlot = ({ slotId, children }: { slotId: string; children: React.ReactNode }) => {
  const [target, setTarget] = useState<HTMLElement | null>(null);
  const cashierLocked = useCashierOperationsLocked();
  useEffect(() => {
    setTarget(document.getElementById(slotId));
  }, [slotId]);
  return target && !cashierLocked ? createPortal(children, target) : null;
};

/** Places its button in the rail's expenses spot, above health and theme. */
export const UtilityRailExpensesSlot = ({ children }: { children: React.ReactNode }) => (
  <UtilityRailSlot slotId={UTILITY_RAIL_EXPENSES_SLOT_ID}>{children}</UtilityRailSlot>
);

/** Places the «Πρόσφατες κλήσεις» button at the top of the rail. */
export const UtilityRailCallsSlot = ({ children }: { children: React.ReactNode }) => (
  <UtilityRailSlot slotId={UTILITY_RAIL_CALLS_SLOT_ID}>{children}</UtilityRailSlot>
);
