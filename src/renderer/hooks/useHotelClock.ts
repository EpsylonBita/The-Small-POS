import { useTerminalSettings } from './useTerminalSettings';
import { branchCalendarClock } from '../utils/room-workflow';
export function useHotelClock() {
  const { getSetting, loaded } = useTerminalSettings();
  const branch = getSetting<string>('terminal', 'branch_id', '');
  const zoneBranch = getSetting<string>('terminal', 'hotel_timezone_branch_id', '');
  const timeZone = branch && branch === zoneBranch ? getSetting<string>('terminal', 'hotel_timezone', '') ?? '' : '';
  // `settingsLoaded` (hotel simulation #38): before the first read of the terminal settings the
  // zone is unknown, not missing; callers wait instead of reporting TIMEZONE_UNAVAILABLE.
  return { timeZone, settingsLoaded: Boolean(loaded), clock: (now = new Date()) => branchCalendarClock(timeZone, now) };
}
