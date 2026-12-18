import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import el from '../../../../locales/el.json';
import type { PosApiResult } from '../../../utils/api-helpers';
import { dispatchApi, type DispatchDevice, type DispatchDriver, type DispatchSettings } from '../dispatch-api';
import DriverPhonesView from '../DriverPhonesView';
import { resetDriverAcceptance, setDriverAssignmentRead } from '../driver-acceptance-store';
import type { DriverAssignment } from '../driver-acceptance';

const release = vi.hoisted(() => ({ available: true }));
vi.mock('../../../../../../shared/pos/driver-download', async (importOriginal) => ({
  ...await importOriginal<typeof import('../../../../../../shared/pos/driver-download')>(),
  get DRIVER_APK_AVAILABLE() { return release.available; },
}));

const api = vi.hoisted(() => ({ get: vi.fn(), post: vi.fn(), put: vi.fn() }));
const orderStore = vi.hoisted(() => ({ orders: [] as Record<string, unknown>[] }));
vi.mock('../../../hooks/useOrderStore', () => ({
  useOrderStore: (select: (state: typeof orderStore) => unknown) => select(orderStore),
}));
vi.mock('../../../utils/api-helpers', () => ({
  posApiGet: api.get,
  posApiPost: api.post,
  posApiPut: api.put,
  isModuleRequiredApiError: (value: string) => value.includes('MODULE_REQUIRED'),
}));
vi.mock('react-i18next', async (importOriginal) => {
  const original = await importOriginal<typeof import('react-i18next')>();
  const { default: i18next } = await import('i18next');
  const locale = (await import('../../../../locales/el.json')).default;
  const instance = i18next.createInstance();
  await instance.init({ lng: 'el', resources: { el: { translation: locale } }, interpolation: { escapeValue: false } });
  return {
    ...original,
    useTranslation: () => ({ t: instance.t, i18n: instance }),
    Trans: (props: React.ComponentProps<typeof original.Trans>) => <original.Trans {...props} i18n={instance} />,
  };
});

const opened = new Date(2026, 10, 26, 14, 32);
const actorStaffId = '32faab99-e36b-4847-ad6d-a648b84da803';
const code = 'K7QM-2RXP';
const copy = el.deliveryDispatch;
const paths = {
  settings: `${dispatchApi}/settings`,
  drivers: `${dispatchApi}/drivers`,
  devices: `${dispatchApi}/devices`,
  pair: `${dispatchApi}/pairing-codes`,
};

const driver = (id: string, name: string, changes: Partial<DispatchDriver> = {}): DispatchDriver => ({
  staff_id: id,
  name,
  shift_open: true,
  duty_status: 'on_duty',
  availability: 'at_store',
  availability_since: opened.toISOString(),
  has_live_device: true,
  location_age_seconds: 15,
  location_uncertain: false,
  ...changes,
});
const phone = (id: string, staffId: string, changes: Partial<DispatchDevice> = {}): DispatchDevice => ({
  id, staff_id: staffId, device_label: 'Samsung A54', paired_at: opened.toISOString(), revoked_at: null, ...changes,
});

let drivers: DispatchDriver[];
let devices: DispatchDevice[];
let settings: DispatchSettings;
let replies: Record<string, PosApiResult<unknown> | Promise<PosApiResult<unknown>>>;
let moduleLost: () => void;

beforeEach(() => {
  release.available = true;
  vi.useFakeTimers();
  vi.setSystemTime(opened);
  vi.spyOn(document, 'hasFocus').mockReturnValue(true);
  if (!HTMLDialogElement.prototype.showModal) {
    Object.defineProperties(HTMLDialogElement.prototype, {
      showModal: { configurable: true, value(this: HTMLDialogElement) { this.open = true; } },
      close: { configurable: true, value(this: HTMLDialogElement) { this.open = false; } },
    });
  }
  moduleLost = vi.fn();
  drivers = [
    driver('store', 'Νίκος Π.'),
    driver('delivery', 'Γιώργος Κ.', { availability: 'away' }),
    driver('uncertain', 'Στέλιος Δ.', { availability: 'away', location_uncertain: true, location_age_seconds: 380 }),
    driver('unknown', 'Ιωάννα Δ.', { availability: 'unknown', availability_since: null, location_uncertain: true, location_age_seconds: null }),
    driver('break', 'Άρης Μ.', { duty_status: 'on_break' }),
    driver('off', 'Μαρία Σ.', { duty_status: 'off_duty' }),
    driver('unpaired', 'Μάκης Τ.', { has_live_device: false }),
  ];
  devices = [phone('phone-1', 'store'), phone('phone-revoked', 'delivery', { revoked_at: opened.toISOString(), device_label: 'Revoked phone' })];
  settings = { settings: { is_enabled: true, mode: 'manual' }, thresholds: {} };
  replies = {};
  api.get.mockImplementation(async (path: string) => replies[path] ?? {
    success: true,
    data: { [paths.settings]: settings, [paths.drivers]: { drivers }, [paths.devices]: { devices } }[path],
  });
  api.put.mockImplementation(async (_path: string, patch: {
    is_enabled?: boolean; mode?: NonNullable<DispatchSettings['settings']>['mode']; thresholds?: DispatchSettings['thresholds'];
  }) => {
    if (patch.is_enabled !== undefined) settings.settings!.is_enabled = patch.is_enabled;
    if (patch.mode) settings.settings!.mode = patch.mode;
    if (patch.thresholds) settings.thresholds = { ...settings.thresholds, ...patch.thresholds };
    return { success: true, data: settings };
  });
  api.post.mockImplementation(async (path: string) => path === paths.pair
    ? { success: true, data: {
      code,
      qr_payload: `thesmall-driver://pair?v=1&code=${code}`,
      expires_at: new Date(Date.now() + 12_000).toISOString(),
    } }
    : { success: true, data: { ok: true } });
});

afterEach(() => {
  cleanup();
  orderStore.orders = [];
  resetDriverAcceptance();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.clearAllMocks();
});

const open = async (actor: string | null = actorStaffId) => {
  const mounted = render(<DriverPhonesView actorStaffId={actor} onModuleLost={moduleLost} />);
  await act(async () => {});
  return mounted;
};
const click = (button: HTMLElement) => act(async () => { fireEvent.click(button); });
const tick = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
const windowEvent = (type: string) => act(async () => { window.dispatchEvent(new Event(type)); });
const button = (name: string) => screen.getByRole('button', { name });
const switchByName = (name: string) => screen.getByRole('switch', { name });
const statusRow = (name: string) => within(screen.getAllByText(name)[0].closest('.pos-row') as HTMLElement);

describe('Windows driver phones', () => {
  it('hides the download before release and keeps pairing available', async () => {
    release.available = false;
    await open();
    expect(screen.queryByText(copy.download)).toBeNull();
    await click(button('Μάκης Τ.'));
    expect(screen.getByRole('img', { name: copy.qrLabel })).toBeInTheDocument();
  });

  it('offers a separate Android installer QR before a shift without issuing a code', async () => {
    drivers = [];
    settings.settings = null;
    await open(null);
    expect(button(copy.download)).toHaveAttribute('aria-expanded', 'false');
    await click(button(copy.download));
    expect(screen.getByRole('img', { name: copy.downloadLabel }).querySelector('path')).toHaveAttribute('d', expect.stringContaining('M'));
    expect(screen.getByText(copy.downloadHelp)).toBeInTheDocument();
    expect(screen.queryByRole('img', { name: copy.qrLabel })).toBeNull();
    await click(button(copy.hideDownload));
    expect(screen.queryByRole('img', { name: copy.downloadLabel })).toBeNull();
    expect(api.post).not.toHaveBeenCalled();
    expect(api.put).not.toHaveBeenCalled();
  });

  it('never displays the temporary pairing secret beside the public installer', async () => {
    await open();
    await click(button(copy.download));
    await click(button('Μάκης Τ.'));
    expect(screen.queryByRole('img', { name: copy.downloadLabel })).toBeNull();
    expect(screen.getByText(code)).toBeInTheDocument();
    await click(button(copy.download));
    expect(screen.queryByRole('img', { name: copy.qrLabel })).toBeNull();
    expect(screen.queryByText(code)).toBeNull();
    expect(screen.getByRole('img', { name: copy.downloadLabel })).toBeInTheDocument();
    await tick(1_000);
    await click(button(copy.hideDownload));
    expect(screen.getByRole('timer')).toHaveTextContent('Λήγει σε 0:11');
    expect(api.post).toHaveBeenCalledTimes(1);
  });

  it('keeps the roster states and appends acceptance details only for paired assignments', async () => {
    const makeAssignment = (staff: string, number: string, changes: Partial<DriverAssignment> = {}) => ({
      order_id: `remote-${number}`, earning_id: `earning-${number}`, driver_staff_id: staff, staff_shift_id: staff,
      assigned_at: new Date(2026, 10, 26, 14, 31).toISOString(),
      accepted_at: null, has_live_device: true, ...changes,
    });
    const assignments = [
      makeAssignment('store', '51', { assigned_at: new Date(2026, 10, 26, 14, 27).toISOString() }),
      makeAssignment('delivery', '52', { accepted_at: opened.toISOString() }),
      makeAssignment('uncertain', '53', { assigned_at: new Date(2026, 10, 26, 14, 29).toISOString() }),
      makeAssignment('unpaired', '54', { has_live_device: false }),
    ];
    orderStore.orders = assignments.map(({ order_id, driver_staff_id }) => ({
      id: `local-${order_id}`, supabase_id: order_id, order_number: order_id.slice(-2),
      order_type: 'delivery', status: 'delivered', driver_id: driver_staff_id,
    }));
    const firstSeen = new Date(2026, 10, 26, 14, 29, 15);
    vi.setSystemTime(firstSeen);
    setDriverAssignmentRead({ server_time: firstSeen.toISOString(), received_at_ms: firstSeen.getTime(), assignments: [assignments[2]] });
    vi.setSystemTime(opened);
    setDriverAssignmentRead({ server_time: opened.toISOString(), received_at_ms: opened.getTime(), assignments });
    await open();
    expect(screen.getByText('#51 · περιμένει αποδοχή από τις 14:31')).toBeInTheDocument();
    expect(screen.getByText('#52 · αποδέχτηκε 14:32')).toBeInTheDocument();
    const overdue = screen.getByText('χωρίς αποδοχή');
    expect(overdue).toHaveClass('text-amber-800');
    expect(overdue.parentElement?.textContent).toBe('#53 · χωρίς αποδοχή από τις 14:29');
    expect(overdue.parentElement).not.toHaveClass('text-amber-800');
    expect(overdue.closest('.pos-row')).toHaveTextContent(copy.states.away);
    expect(screen.queryByText(/#54/)).toBeNull();
    act(() => setDriverAssignmentRead(null));
    expect(screen.queryByText('χωρίς αποδοχή')).toBeNull();
  });

  it('renders every roster state, with the matching time, signal, and action', async () => {
    await open();
    const rows = [
      ['Νίκος Π.', copy.states.atStore],
      ['Γιώργος Κ.', copy.states.away],
      ['Στέλιος Δ.', copy.states.away],
      ['Ιωάννα Δ.', copy.states.onDuty],
      ['Άρης Μ.', copy.states.onBreak],
      ['Μαρία Σ.', copy.states.offDuty],
      ['Μάκης Τ.', copy.states.noPhone],
    ];
    for (const [name, state] of rows) {
      const row = statusRow(name);
      expect(row.getByText(state)).toBeInTheDocument();
      expect(row.getByRole('button', { name: state === copy.states.noPhone ? copy.pair : copy.correct })).toBeInTheDocument();
    }
    expect(statusRow('Νίκος Π.').getByText('από τις 14:32')).toBeInTheDocument();
    expect(statusRow('Στέλιος Δ.').getByText(copy.states.uncertain)).toBeInTheDocument();
    expect(statusRow('Στέλιος Δ.').getByText('τελευταίο σήμα πριν από 6 λεπτά')).toBeInTheDocument();
    expect(statusRow('Ιωάννα Δ.').getByText(copy.noSignal)).toBeInTheDocument();
    expect(screen.getByText('Τελευταία ενημέρωση 14:32')).toBeInTheDocument();
    expect(screen.getByText('Samsung A54 · συνδέθηκε 26/11')).toBeInTheDocument();
    expect(screen.queryByText(/Revoked phone/)).toBeNull();
  });

  it.each([
    [7140, 'τελευταίο σήμα πριν από 119 λεπτά'],
    [7200, 'τελευταίο σήμα πριν από 2 ώρες'],
    [172799, 'τελευταίο σήμα πριν από 47 ώρες'],
    [172800, 'τελευταίο σήμα πριν από 2 ημέρες'],
  ])('writes a signal of %s seconds as «%s»', async (age, text) => {
    drivers.find((row) => row.staff_id === 'uncertain')!.location_age_seconds = age;
    await open();
    expect(statusRow('Στέλιος Δ.').getByText(text)).toBeInTheDocument();
  });

  it.each([
    [copy.correctAtStore, 'at_store'],
    [copy.correctAway, 'away'],
  ])('sends a correction with the checked-in staff ID when choosing %s', async (label, availability) => {
    await open();
    await click(statusRow('Νίκος Π.').getByRole('button', { name: copy.correct }));
    expect(api.post).not.toHaveBeenCalled();
    expect(screen.getByRole('dialog', { name: copy.correct })).toBeInTheDocument();
    await click(button(label));
    expect(api.post).toHaveBeenCalledExactlyOnceWith(`${paths.drivers}/store/availability`, {
      availability, actor_staff_id: actorStaffId,
    });
  });

  it('confirms shutting down and can turn the function back on', async () => {
    await open();
    await click(switchByName(copy.functionOn));
    expect(api.put).not.toHaveBeenCalled();
    expect(screen.getByRole('dialog', { name: copy.confirmOff })).toBeInTheDocument();
    await click(button(copy.cancel));
    expect(api.put).not.toHaveBeenCalled();
    await click(switchByName(copy.functionOn));
    await click(button(copy.turnOff));
    expect(api.put).toHaveBeenCalledExactlyOnceWith(paths.settings, { is_enabled: false, actor_staff_id: actorStaffId });
    expect(screen.queryByText(copy.drivers)).toBeNull();
    expect(button(copy.revoke)).toBeInTheDocument();
    await click(switchByName(copy.functionOff));
    expect(api.put).toHaveBeenLastCalledWith(paths.settings, { is_enabled: true, actor_staff_id: actorStaffId });
  });

  it('inside Settings drops its own heading and card but keeps the switch and its name', async () => {
    const { container } = render(<DriverPhonesView embedded actorStaffId={actorStaffId} onModuleLost={moduleLost} />);
    await act(async () => {});
    expect(screen.queryByRole('heading', { level: 1 })).toBeNull();
    const section = container.querySelector('section.driver-phones');
    expect(section).toHaveClass('driver-phones--embedded');
    expect(screen.getByRole('region', { name: copy.title })).toBe(section);
    expect(switchByName(copy.functionOn)).toBeInTheDocument();
  });

  it('keeps its own heading on the delivery page', async () => {
    await open();
    expect(screen.getByRole('heading', { level: 1, name: copy.title })).toBeInTheDocument();
    expect(document.querySelector('section.driver-phones')).not.toHaveClass('driver-phones--embedded');
  });

  it('defaults mobile card terminals to yes and saves the threshold alone', async () => {
    await open();
    await click(switchByName(copy.cardTerminalYes));
    expect(api.put).toHaveBeenCalledExactlyOnceWith(paths.settings, {
      thresholds: { drivers_have_card_terminal: false }, actor_staff_id: actorStaffId,
    });
    expect(switchByName(copy.cardTerminalNo)).toHaveAttribute('aria-checked', 'false');
  });

  it('saves each dispatch mode and shows its description', async () => {
    await open();
    expect(screen.getByText(copy.modeHelp.manual)).toBeInTheDocument();
    expect(screen.queryByText(copy.modeHelp.eligibleDrivers)).toBeNull();
    for (const mode of ['suggest', 'auto', 'manual'] as const) {
      await click(screen.getByRole('radio', { name: copy[mode] }));
      expect(api.put).toHaveBeenLastCalledWith(paths.settings, { mode, actor_staff_id: actorStaffId });
      expect(screen.getByRole('radio', { name: copy[mode] })).toBeChecked();
      expect(screen.getByText(copy.modeHelp[mode])).toBeInTheDocument();
      expect(Boolean(screen.queryByText(copy.modeHelp.eligibleDrivers))).toBe(mode !== 'manual');
    }
    expect(api.put).toHaveBeenCalledTimes(3);
  });

  it('shows the QR, code and countdown, then hides the code and allows a fresh one', async () => {
    await open();
    await click(statusRow('Μάκης Τ.').getByRole('button', { name: copy.pair }));
    expect(api.post).toHaveBeenCalledExactlyOnceWith(paths.pair, { staff_id: 'unpaired', actor_staff_id: actorStaffId });
    expect(button('Μάκης Τ.')).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByRole('img', { name: copy.qrLabel }).querySelector('path')).toHaveAttribute('d', expect.stringContaining('M'));
    expect(screen.getByText(code)).toBeInTheDocument();
    expect(screen.getByRole('timer')).toHaveTextContent('Λήγει σε 0:12');
    expect(screen.getByText(copy.steps.pin)).toBeInTheDocument();
    await tick(1_000);
    expect(screen.getByRole('timer')).toHaveTextContent('Λήγει σε 0:11');
    await tick(11_000);
    expect(screen.queryByRole('img', { name: copy.qrLabel })).toBeNull();
    expect(screen.queryByText(code)).toBeNull();
    expect(screen.getByText(copy.expired)).toBeInTheDocument();
    await click(button(copy.newCode));
    expect(api.post).toHaveBeenCalledTimes(2);
    expect(screen.getByText(code)).toBeInTheDocument();
  });

  it('polls at five seconds while pairing and clears when a phone appears', async () => {
    await open();
    await click(button('Μάκης Τ.'));
    devices = [...devices, phone('phone-2', 'unpaired', { device_label: 'Motorola G54' })];
    api.get.mockClear();
    await tick(4_999);
    expect(api.get).not.toHaveBeenCalled();
    await tick(1);
    expect(api.get).toHaveBeenCalledWith(paths.devices);
    expect(screen.getByText('Motorola G54 · συνδέθηκε 26/11')).toBeInTheDocument();
    expect(screen.queryByText(code)).toBeNull();
    expect(screen.queryByRole('img', { name: copy.qrLabel })).toBeNull();
    expect(screen.queryByRole('button', { name: copy.newCode })).toBeNull();
  });

  it('asks once and sends a revoke with the checked-in staff ID', async () => {
    await open();
    await click(button(copy.revoke));
    expect(api.post).not.toHaveBeenCalled();
    const dialog = screen.getByRole('dialog', { name: 'Να αποσυνδεθεί το κινητό του Νίκος Π.;' });
    await click(within(dialog).getByRole('button', { name: copy.revoke }));
    expect(api.post).toHaveBeenCalledExactlyOnceWith(`${paths.devices}/phone-1/revoke`, { actor_staff_id: actorStaffId });
  });

  it("works with the till's general login and lets the server record the till", async () => {
    await open(null);
    await click(switchByName(copy.functionOn));
    await click(button(copy.turnOff));
    expect(api.put).toHaveBeenCalledExactlyOnceWith(paths.settings, { is_enabled: false });
    await click(switchByName(copy.functionOff));
    expect(api.put).toHaveBeenLastCalledWith(paths.settings, { is_enabled: true });
    await click(statusRow('Μάκης Τ.').getByRole('button', { name: copy.pair }));
    expect(api.post).toHaveBeenLastCalledWith(paths.pair, { staff_id: 'unpaired' });
    await click(button(copy.revoke));
    await click(within(screen.getByRole('dialog')).getByRole('button', { name: copy.revoke }));
    expect(api.post).toHaveBeenLastCalledWith(`${paths.devices}/phone-1/revoke`, {});
  });

  // Founder, 06/12/2026: one lost answer removed a code that was still valid while a driver was scanning.
  it.each([{ stale: true }, { source: 'cache' as const }])('makes a saved answer read-only, hides the code and shows it again on the next live answer (%j)', async marker => {
    await open();
    await click(button('Μάκης Τ.'));
    replies[paths.devices] = {
      success: true, ...marker, data: { devices },
      cachedAt: new Date(2026, 10, 26, 14, 8).toISOString(),
    };
    await tick(5_000);
    expect(screen.getByText('Χωρίς σύνδεση. Τα στοιχεία είναι από τις 14:08.')).toBeInTheDocument();
    expect(screen.getByText('Samsung A54 · συνδέθηκε 26/11')).toBeInTheDocument();
    expect(screen.queryByRole('button')).toBeNull();
    expect(screen.queryByRole('switch')).toBeNull();
    expect(screen.queryByRole('img', { name: copy.qrLabel })).toBeNull();
    expect(screen.queryByText(code)).toBeNull();
    delete replies[paths.devices];
    await tick(5_000);
    expect(screen.getByText(code)).toBeInTheDocument();
    expect(screen.getByRole('timer')).toHaveTextContent('Λήγει σε 0:02');
    expect(api.post).toHaveBeenCalledTimes(1);
  });

  it('keeps the code through a failed read and shows it again when the server answers', async () => {
    await open();
    await click(button('Μάκης Τ.'));
    replies[paths.drivers] = { success: false, status: 500, error: 'Internal Server Error' };
    await tick(5_000);
    expect(screen.getByRole('alert')).toHaveTextContent(copy.generalError);
    expect(screen.queryByText(code)).toBeNull();
    delete replies[paths.drivers];
    await tick(5_000);
    expect(screen.getByText(code)).toBeInTheDocument();
    expect(api.post).toHaveBeenCalledTimes(1);
  });

  it('keeps the code through a moment offline and shows it again when the till reconnects', async () => {
    await open();
    await click(button('Μάκης Τ.'));
    await windowEvent('offline');
    expect(screen.queryByText(code)).toBeNull();
    await windowEvent('online');
    expect(screen.getByText(code)).toBeInTheDocument();
    expect(api.post).toHaveBeenCalledTimes(1);
  });

  it('clears data and the active pairing code on a 403 even with a saved sibling answer', async () => {
    await open();
    await click(button('Μάκης Τ.'));
    let finishDevices!: (result: PosApiResult<unknown>) => void;
    replies[paths.devices] = new Promise(resolve => { finishDevices = resolve; });
    replies[paths.drivers] = { success: false, status: 403, error: 'DISPATCH_DISABLED' };
    await tick(5_000);
    expect(screen.getByRole('alert')).toHaveTextContent(copy.generalError);
    expect(screen.queryByText(copy.drivers)).toBeNull();
    expect(screen.queryByText(copy.phones)).toBeNull();
    expect(screen.queryByText(code)).toBeNull();
    expect(screen.queryByRole('switch')).toBeNull();
    await act(async () => {
      finishDevices({ success: true, source: 'cache', data: { devices }, cachedAt: opened.toISOString() });
    });
    expect(screen.queryByText(copy.phones)).toBeNull();
  });

  it('offers the switch on a branch where nobody has switched the function on yet', async () => {
    settings = { settings: null, thresholds: { drivers_have_card_terminal: true } };
    devices = [];
    api.put.mockImplementationOnce(async () => {
      settings = { ...settings, settings: { is_enabled: true, mode: 'manual' } };
      return { success: true, data: settings };
    });
    await open();
    expect(screen.queryByText(copy.mainTillOnly)).toBeNull();
    expect(api.get).not.toHaveBeenCalledWith(paths.drivers);
    const off = screen.getByRole('switch', { name: copy.functionOff });
    expect(off).toBeEnabled();
    expect(off).not.toBeChecked();
    await click(off);
    expect(api.put).toHaveBeenCalledExactlyOnceWith(paths.settings, { is_enabled: true, actor_staff_id: actorStaffId });
    expect(screen.getByRole('switch', { name: copy.functionOn })).toBeChecked();
    expect(api.get).toHaveBeenCalledWith(paths.drivers);
  });

  it('shows only the main till message on a main-terminal refusal', async () => {
    replies[paths.settings] = { success: false, status: 403, code: 'DISPATCH_NOT_RESPONSIBLE_TERMINAL' };
    const { container } = await open();
    expect(container.textContent).toBe(copy.mainTillOnly);
    expect(api.get).toHaveBeenCalledExactlyOnceWith(paths.settings);
  });

  it('leaves the screen when the module is refused', async () => {
    replies[paths.settings] = { success: false, status: 403, error: 'MODULE_REQUIRED (HTTP 403)' };
    const { container } = await open();
    expect(container.textContent).toBe('');
    expect(moduleLost).toHaveBeenCalledOnce();
  });

  it('reloads on focus and reconnect and stops polling while blurred or unmounted', async () => {
    const { unmount } = await open();
    api.get.mockClear();
    await tick(29_999);
    expect(api.get).not.toHaveBeenCalled();
    await tick(1);
    expect(api.get).toHaveBeenCalledWith(paths.drivers);
    await click(button('Μάκης Τ.'));
    await windowEvent('blur');
    expect(screen.queryByText(code)).toBeNull();
    api.get.mockClear();
    await tick(60_000);
    expect(api.get).not.toHaveBeenCalled();
    await windowEvent('focus');
    expect(api.get).toHaveBeenCalledWith(paths.devices);
    expect(screen.queryByText(code)).toBeNull();
    api.get.mockClear();
    await windowEvent('online');
    expect(api.get).toHaveBeenCalledWith(paths.devices);
    unmount();
    api.get.mockClear();
    await tick(60_000);
    await windowEvent('focus');
    await windowEvent('online');
    expect(api.get).not.toHaveBeenCalled();
  });
});
