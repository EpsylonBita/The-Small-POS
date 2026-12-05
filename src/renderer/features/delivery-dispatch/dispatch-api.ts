import { isModuleRequiredApiError, posApiGet, type PosApiResult } from '../../utils/api-helpers';

export const dispatchApi = '/api/pos/delivery-dispatch';

export interface DispatchDriver {
  staff_id: string;
  name: string;
  shift_open: boolean;
  duty_status: 'off_duty' | 'on_duty' | 'on_break';
  availability: 'unknown' | 'at_store' | 'away';
  availability_since: string | null;
  has_live_device: boolean;
  location_age_seconds: number | null;
  location_uncertain: boolean;
}

export interface DispatchDevice {
  id: string;
  staff_id: string;
  device_label: string | null;
  paired_at: string;
  revoked_at: string | null;
}

export interface DispatchSettings {
  settings: { is_enabled: boolean; mode: 'manual' | 'suggest' | 'auto' } | null;
  thresholds: { drivers_have_card_terminal?: boolean | null };
}

export interface PairingCode {
  code: string;
  expires_at: string;
  qr_payload: string;
}

export interface DispatchSnapshot {
  settings: DispatchSettings;
  drivers: DispatchDriver[];
  devices: DispatchDevice[];
  updatedAt: number | null;
}

export function isSavedAnswer(result: PosApiResult<unknown>) {
  // posApiGet maps the bridge's offlineFallback marker to stale/source.
  return result.stale === true || result.source === 'cache';
}

export function isForbiddenAnswer(result: PosApiResult<unknown>) {
  return result.status === 401 || result.status === 403;
}

export type DispatchError = 'moduleLost' | 'mainTillOnly' | 'driverNotFound' | 'generalError';

export function dispatchError(result: PosApiResult<unknown>): DispatchError {
  const error = `${result.code ?? ''} ${result.error ?? ''}`;
  if (isModuleRequiredApiError(error)) return 'moduleLost';
  if (error.includes('DISPATCH_NOT_RESPONSIBLE_TERMINAL')) return 'mainTillOnly';
  if (error.includes('DRIVER_NOT_FOUND')) return 'driverNotFound';
  return 'generalError';
}

type DispatchRead =
  | { status: 'live' | 'offline'; snapshot: DispatchSnapshot }
  | { status: 'error'; error: DispatchError; forbidden: boolean };

export async function readDispatch(
  isCurrent: () => boolean,
  onUntrustedAnswer: (answer: PosApiResult<unknown>) => void,
): Promise<DispatchRead | undefined> {
  const read = async <T,>(path: string) => {
    const answer = await posApiGet<T>(`${dispatchApi}/${path}`);
    if (isCurrent() && (isSavedAnswer(answer) || isForbiddenAnswer(answer))) onUntrustedAnswer(answer);
    return answer;
  };
  const settings = await read<DispatchSettings>('settings');
  if (!isCurrent()) return;
  if (!settings.success || !settings.data) {
    return { status: 'error', error: dispatchError(settings), forbidden: isForbiddenAnswer(settings) };
  }

  const [drivers, devices] = await Promise.all([
    settings.data.settings?.is_enabled
      ? read<{ drivers: DispatchDriver[] }>('drivers')
      : undefined,
    read<{ devices: DispatchDevice[] }>('devices'),
  ]);
  if (!isCurrent()) return;
  const answers = [settings, drivers, devices].filter(answer => answer !== undefined);
  const refusal = answers.find(answer => dispatchError(answer) === 'moduleLost')
    ?? answers.find(answer => dispatchError(answer) === 'mainTillOnly')
    ?? answers.find(isForbiddenAnswer);
  if (refusal) return { status: 'error', error: dispatchError(refusal), forbidden: true };

  const saved = answers.filter(isSavedAnswer);
  if (!saved.length && answers.some(answer => !answer.success || !answer.data)) {
    return { status: 'error', error: 'generalError', forbidden: false };
  }

  const savedTimes = saved.map(answer => Date.parse(answer.cachedAt ?? '')).filter(Number.isFinite);
  return {
    status: saved.length ? 'offline' : 'live',
    snapshot: {
      settings: settings.data,
      drivers: drivers?.data?.drivers ?? [],
      devices: devices.data?.devices?.filter(device => device.revoked_at === null) ?? [],
      updatedAt: saved.length ? (savedTimes.length ? Math.min(...savedTimes) : null) : Date.now(),
    },
  };
}
