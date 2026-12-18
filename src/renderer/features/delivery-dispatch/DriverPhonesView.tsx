import { useEffect, useId, useMemo, useRef, useState, type ReactNode } from 'react';
import { QrCode, X } from 'lucide-react';
import { DRIVER_APK_AVAILABLE, driverQr } from '../../../../../shared/pos/driver-download';
import { Trans, useTranslation } from 'react-i18next';
import { SegmentedControl, SettingsGroup, SettingsRow, StatusLine, solidButton } from '../../components/settings/SettingsKit';
import { encodeSupportQr, supportCountdown } from '../../components/support/SupportCodeScreen';
import { POSGlassSwitch } from '../../components/ui/pos-glass-components';
import { posApiPost, posApiPut } from '../../utils/api-helpers';
import { dispatchApi, type DispatchDevice, type DispatchDriver, type PairingCode } from './dispatch-api';
import { useDriverPhones } from './useDriverPhones';
import type { DispatchMode } from './dispatch-plan-store';
import { formatGridOrderNumber } from '../../utils/gridOrderNumber';
import { ACCEPTANCE_WARNING } from './DriverAcceptanceLine';
import { useAcceptanceOrders, type AcceptanceOrderRow } from './useAcceptanceOrders';
import './driver-phones.css';

const timeFormat = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const dateFormat = new Intl.DateTimeFormat('en-GB', { day: '2-digit', month: '2-digit' });

function formatTimestamp(value: string | number | null, format = timeFormat) {
  const timestamp = typeof value === 'number' ? value : Date.parse(value ?? '');
  return Number.isFinite(timestamp) ? format.format(timestamp) : '';
}

function driverState(driver: DispatchDriver, hasPhone: boolean) {
  if (!hasPhone) return 'noPhone';
  if (driver.duty_status === 'on_break') return 'onBreak';
  if (driver.duty_status === 'off_duty') return 'offDuty';
  if (driver.availability === 'at_store') return 'atStore';
  if (driver.availability === 'away') return 'away';
  return 'onDuty';
}

/** Minutes, then hours from 2 hours and days from 2 days: a phone off since yesterday must not read «900 λεπτά». */
function signalAge(seconds: number) {
  const minutes = Math.floor(seconds / 60);
  if (minutes < 120) return { key: 'lastSignal', n: minutes };
  const hours = Math.floor(minutes / 60);
  return hours < 48 ? { key: 'lastSignalHours', n: hours } : { key: 'lastSignalDays', n: Math.floor(hours / 24) };
}

function DriverStatus({ driver, hasPhone }: { driver: DispatchDriver; hasPhone: boolean }) {
  const { t } = useTranslation();
  const state = driverState(driver, hasPhone);
  const since = formatTimestamp(driver.availability_since);
  const uncertain = hasPhone && driver.location_uncertain;
  const signal = driver.location_age_seconds === null ? null : signalAge(driver.location_age_seconds);
  return (
    <span className="driver-phones__detail">
      {/* Colour only for the state that matters: green when the driver is at the store and free. */}
      <StatusLine tone={state === 'atStore' ? 'ok' : 'idle'} className={`driver-phones__state--${state}`}>
        {t(`deliveryDispatch.states.${state}`)}
      </StatusLine>
      {uncertain && <StatusLine tone="warn" className="driver-phones__uncertain">{t('deliveryDispatch.states.uncertain')}</StatusLine>}
      {(state === 'atStore' || state === 'away') && since && (
        <span>{t('deliveryDispatch.since', { time: since })}</span>
      )}
      {uncertain && (
        <span>{signal ? t(`deliveryDispatch.${signal.key}`, { n: signal.n }) : t('deliveryDispatch.noSignal')}</span>
      )}
    </span>
  );
}

function DriverAcceptanceDetail({ row }: { row: AcceptanceOrderRow }) {
  const { t } = useTranslation();
  const { assignment, startAt, state, order } = row;
  const number = formatGridOrderNumber(order);
  const time = formatTimestamp(assignment.accepted_at ?? startAt);
  const key = state === 'accepted' ? 'driverAcceptance.detailAccepted'
    : state === 'overdue' ? 'driverAcceptance.detailOverdue' : 'driverAcceptance.detailWaiting';
  return (
    <span className="driver-phones__detail">
      {state === 'overdue'
        ? <span><Trans i18nKey={key} t={t} values={{ number, time }}
            components={{ state: <span className={ACCEPTANCE_WARNING} /> }} /></span>
        : <span>{t(key, { number, time })}</span>}
    </span>
  );
}

function DispatchSwitch({ label, checked, disabled, onChange }: {
  label: string;
  checked: boolean;
  disabled: boolean;
  onChange: (checked: boolean) => void;
}) {
  const id = useId();
  return (
    <div className="driver-phones__switch">
      <POSGlassSwitch id={id} aria-label={label} checked={checked} disabled={disabled} onChange={onChange} />
      <label htmlFor={id}>{label}</label>
    </div>
  );
}

function DriverQr({ source, label }: { source: PairingCode | 'download'; label: string }) {
  const qr = useMemo(() => driverQr(source, encodeSupportQr), [source]);
  if (!qr) return null;
  return (
    <svg className="driver-phones__qr" role="img" aria-label={label} width={qr.width} height={qr.width}
      viewBox={`0 0 ${qr.size} ${qr.size}`} shapeRendering="crispEdges">
      <rect width={qr.size} height={qr.size} fill="#ffffff" />
      <path d={qr.path} fill="#000000" />
    </svg>
  );
}

function DispatchDialog({ title, onCancel, children }: {
  title: string;
  onCancel: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const titleId = useId();
  const cancelRef = useRef<HTMLButtonElement>(null);
  const { t } = useTranslation();
  useEffect(() => {
    const dialog = ref.current;
    dialog?.showModal();
    cancelRef.current?.focus();
    return () => dialog?.close();
  }, []);

  return (
    <dialog ref={ref} className="driver-phones-dialog pos-dialog-glass" aria-labelledby={titleId}
      onCancel={event => { event.preventDefault(); onCancel(); }}>
      <h2 id={titleId}>{title}</h2>
      <div className="driver-phones-dialog__actions">
        {children}
        <button ref={cancelRef} type="button" className={solidButton()} onClick={onCancel}>{t('deliveryDispatch.cancel')}</button>
      </div>
    </dialog>
  );
}

type Confirmation =
  | { kind: 'disable' }
  | { kind: 'correct'; staffId: string }
  | { kind: 'revoke'; deviceId: string };

type SettingsPatch = { is_enabled: boolean } | { mode: DispatchMode } | { thresholds: { drivers_have_card_terminal: boolean } };

export default function DriverPhonesView({ actorStaffId, onModuleLost, embedded = false }: {
  actorStaffId: string | null;
  onModuleLost: () => void;
  /** Inside Settings the pane already shows the title, so the view drops its own heading and card. */
  embedded?: boolean;
}) {
  const { t } = useTranslation();
  const { screen, pairing, setPairing, remainingMs, focused, setNow, busy, mutate, refresh } = useDriverPhones(onModuleLost);
  const acceptanceOrders = useAcceptanceOrders();
  const [confirmation, setConfirmation] = useState<Confirmation | null>(null);
  const [downloadOpen, setDownloadOpen] = useState(false);
  const titleId = useId();
  const live = screen.status === 'live';
  const offline = screen.status === 'offline';
  const snapshot = 'snapshot' in screen ? screen.snapshot : undefined;
  const updatedAt = formatTimestamp(snapshot?.updatedAt ?? null);
  const enabled = snapshot?.settings.settings?.is_enabled === true;
  const mode = snapshot?.settings.settings?.mode ?? 'manual';
  const hasCardTerminal = snapshot?.settings.thresholds?.drivers_have_card_terminal ?? true;
  const drivers = snapshot?.drivers ?? [];
  const devices = snapshot?.devices ?? [];
  const pairedStaff = new Set(devices.map(device => device.staff_id));
  const driverNames = new Map(drivers.map(driver => [driver.staff_id, driver.name]));
  const hasPhone = (driver: DispatchDriver) => driver.has_live_device || pairedStaff.has(driver.staff_id);
  const anyOnShift = drivers.some(driver => driver.shift_open);
  const candidates = drivers.filter(driver => driver.shift_open && !hasPhone(driver));
  // Founder, 06/12/2026 («Ναι, και με τον γενικό»): the switches and pairing work with the till's
  // general login too. A known staff member is sent as the actor; otherwise the server records the till.
  const actions = live;
  const actor = actorStaffId ? { actor_staff_id: actorStaffId } : {};
  const selectedDriver = drivers.find(driver => driver.staff_id === pairing?.staffId && !hasPhone(driver));
  const liveCode = selectedDriver && focused && remainingMs > 0 ? pairing?.code : null;
  const showPairing = actions && enabled && (anyOnShift || Boolean(selectedDriver));
  const correctDriver = confirmation?.kind === 'correct' && enabled
    ? drivers.find(driver => driver.staff_id === confirmation.staffId && hasPhone(driver))
    : undefined;
  const revokeDevice = confirmation?.kind === 'revoke'
    ? devices.find(device => device.id === confirmation.deviceId)
    : undefined;

  useEffect(() => {
    if (!live) setConfirmation(null);
  }, [live]);

  const cancel = () => setConfirmation(null);
  const saveSettings = (patch: SettingsPatch) => {
    cancel();
    if ('is_enabled' in patch && !patch.is_enabled) setPairing(null);
    void mutate(() => posApiPut(`${dispatchApi}/settings`, { ...patch, ...actor }));
  };
  const pair = (staffId: string) => {
    if (!actions || busy) return;
    setDownloadOpen(false);
    setPairing(null);
    void mutate(
      () => posApiPost<PairingCode>(`${dispatchApi}/pairing-codes`, { staff_id: staffId, ...actor }),
      code => {
        const now = Date.now();
        setNow(now);
        setPairing({ staffId, code: Date.parse(code.expires_at) > now ? code : null });
      },
    );
  };
  const correct = (staffId: string, availability: 'at_store' | 'away') => {
    cancel();
    void mutate(() => posApiPost(`${dispatchApi}/drivers/${encodeURIComponent(staffId)}/availability`, {
      availability, ...actor,
    }));
  };
  const revoke = (device: DispatchDevice) => {
    cancel();
    void mutate(() => posApiPost(`${dispatchApi}/devices/${encodeURIComponent(device.id)}/revoke`, actor));
  };

  if (screen.status === 'error' && screen.error === 'moduleLost') return null;
  if (screen.status === 'error' && screen.error === 'mainTillOnly') {
    return <p className="driver-phones__notice" role="status">{t('deliveryDispatch.mainTillOnly')}</p>;
  }

  return (
    <section
      className={embedded ? 'driver-phones driver-phones--embedded' : 'driver-phones'}
      {...(embedded ? { 'aria-label': t('deliveryDispatch.title') } : { 'aria-labelledby': titleId })}
    >
      <header className="driver-phones__header">
        <div>
          {!embedded && <h1 id={titleId}>{t('deliveryDispatch.title')}</h1>}
          {updatedAt && <p className="driver-phones__muted">{t('deliveryDispatch.lastRefresh', { time: updatedAt })}</p>}
        </div>
        {actions && (
          <div className="driver-phones__controls">
            <DispatchSwitch label={t(enabled ? 'deliveryDispatch.functionOn' : 'deliveryDispatch.functionOff')}
              checked={enabled} disabled={busy} onChange={next => next ? saveSettings({ is_enabled: true }) : setConfirmation({ kind: 'disable' })} />
            <DispatchSwitch label={t(hasCardTerminal ? 'deliveryDispatch.cardTerminalYes' : 'deliveryDispatch.cardTerminalNo')}
              checked={hasCardTerminal} disabled={busy} onChange={next => saveSettings({ thresholds: { drivers_have_card_terminal: next } })} />
            <div className="driver-phones__mode">
              <SegmentedControl<DispatchMode>
                ariaLabel={t('deliveryDispatch.modeLabel')}
                value={mode}
                options={[
                  { value: 'manual', label: t('deliveryDispatch.manual') },
                  { value: 'suggest', label: t('deliveryDispatch.suggest') },
                  { value: 'auto', label: t('deliveryDispatch.auto') },
                ]}
                disabled={busy}
                onChange={next => {
                  if (next !== mode) saveSettings({ mode: next });
                }}
              />
              <p className="driver-phones__muted">{t(`deliveryDispatch.modeHelp.${mode}`)}</p>
              {mode !== 'manual' && <p className="driver-phones__muted">{t('deliveryDispatch.modeHelp.eligibleDrivers')}</p>}
            </div>
          </div>
        )}
      </header>
      {offline && (
        <p role="status" className="driver-phones__muted">
          {updatedAt ? t('deliveryDispatch.offline', { time: updatedAt }) : t('deliveryDispatch.offlineNoTime')}
        </p>
      )}
      {screen.status === 'loading' && <p role="status">{t('common.loading')}</p>}
      {screen.status === 'error' && (
        <div className="driver-phones__error">
          <p role="alert">{t(`deliveryDispatch.${screen.error}`)}</p>
          <button type="button" className={solidButton()} onClick={() => void refresh()}>{t('deliveryDispatch.retry')}</button>
        </div>
      )}
      {actions && DRIVER_APK_AVAILABLE && (
        <div className="driver-phones__download">
          <button type="button" className={solidButton()} aria-expanded={downloadOpen}
            onClick={() => setDownloadOpen(open => !open)}>
            {downloadOpen ? <X size={18} aria-hidden /> : <QrCode size={18} aria-hidden />}
            {t(downloadOpen ? 'deliveryDispatch.hideDownload' : 'deliveryDispatch.download')}
          </button>
          {downloadOpen && (
            <div className="driver-phones__code-layout">
              <DriverQr source="download" label={t('deliveryDispatch.downloadLabel')} />
              <p className="driver-phones__muted">{t('deliveryDispatch.downloadHelp')}</p>
            </div>
          )}
        </div>
      )}
      {snapshot && (
        <div className={showPairing ? 'driver-phones__body driver-phones__body--pairing' : 'driver-phones__body'}>
          <div className="driver-phones__lists">
            {enabled && (
              <SettingsGroup title={t('deliveryDispatch.drivers')} className="driver-phones__rows">
                {drivers.length === 0 && <p className="driver-phones__muted">{t('deliveryDispatch.noDrivers')}</p>}
                {drivers.map(driver => (
                  <SettingsRow key={driver.staff_id} title={driver.name} help={<>
                    <DriverStatus driver={driver} hasPhone={hasPhone(driver)} />
                    {acceptanceOrders.filter(row => row.assignment.driver_staff_id === driver.staff_id)
                      .map(row => <DriverAcceptanceDetail key={row.key} row={row} />)}
                  </>}
                    control={actions && (hasPhone(driver) ? (
                      <button type="button" className={solidButton()} disabled={busy}
                        onClick={() => setConfirmation({ kind: 'correct', staffId: driver.staff_id })}>{t('deliveryDispatch.correct')}</button>
                    ) : (
                      <button type="button" className={solidButton()} disabled={busy}
                        onClick={() => pair(driver.staff_id)}>{t('deliveryDispatch.pair')}</button>
                    ))} />
                ))}
              </SettingsGroup>
            )}
            <SettingsGroup title={t('deliveryDispatch.phones')} className="driver-phones__rows">
              {devices.length === 0 && <p className="driver-phones__muted">{t('deliveryDispatch.noPhones')}</p>}
              {devices.map(device => {
                const name = driverNames.get(device.staff_id);
                const label = device.device_label || t('deliveryDispatch.unlabeledPhone');
                const line = t('deliveryDispatch.phoneLine', { label, date: formatTimestamp(device.paired_at, dateFormat) });
                return (
                  <SettingsRow key={device.id} title={name || <span className="driver-phones__muted">{line}</span>} help={name ? line : undefined}
                    control={actions && (
                      <button type="button" className={`${solidButton('danger')} driver-phones__revoke`} disabled={busy}
                        onClick={() => setConfirmation({ kind: 'revoke', deviceId: device.id })}>{t('deliveryDispatch.revoke')}</button>
                    )} />
                );
              })}
            </SettingsGroup>
          </div>
          {showPairing && (
            <section className="driver-phones__pairing" aria-label={t('deliveryDispatch.pair')}>
              <h2>{t('deliveryDispatch.pair')}</h2>
              <div className="driver-phones__pair-box">
                {candidates.length === 0 && !selectedDriver ? (
                  <p className="driver-phones__muted">{t('deliveryDispatch.everyonePaired')}</p>
                ) : (
                  <>
                    {candidates.length > 0 && (
                      <div className="driver-phones__chips">
                        {candidates.map(driver => (
                          <button key={driver.staff_id} type="button" className={solidButton()}
                            aria-pressed={driver.staff_id === selectedDriver?.staff_id} disabled={busy}
                            onClick={() => pair(driver.staff_id)}>{driver.name}</button>
                        ))}
                      </div>
                    )}
                    {!selectedDriver && <p className="driver-phones__muted">{t('deliveryDispatch.pickDriver')}</p>}
                    {selectedDriver && focused && !downloadOpen && (
                      <>
                        <div className="driver-phones__code-layout">
                          {liveCode && (
                            <div data-support-secret>
                              <DriverQr source={liveCode} label={t('deliveryDispatch.qrLabel')} />
                            </div>
                          )}
                          <div>
                            {liveCode ? (
                              <div data-support-secret>
                                <p className="driver-phones__code">{liveCode.code}</p>
                                <p role="timer" className="driver-phones__muted">{t('deliveryDispatch.expires', { time: supportCountdown(remainingMs) })}</p>
                              </div>
                            ) : <p role="status">{t('deliveryDispatch.expired')}</p>}
                            <button type="button" className={solidButton()} disabled={busy}
                              onClick={() => pair(selectedDriver.staff_id)}>{t('deliveryDispatch.newCode')}</button>
                          </div>
                        </div>
                        {liveCode && (
                          <ol className="driver-phones__steps">
                            <li>{t('deliveryDispatch.steps.open')}</li>
                            <li>{t('deliveryDispatch.steps.scan')}</li>
                            <li>{t('deliveryDispatch.steps.pin')}</li>
                          </ol>
                        )}
                      </>
                    )}
                  </>
                )}
              </div>
            </section>
          )}
        </div>
      )}
      {actions && confirmation?.kind === 'disable' && enabled && (
        <DispatchDialog title={t('deliveryDispatch.confirmOff')} onCancel={cancel}>
          <button type="button" className={solidButton('danger')} onClick={() => saveSettings({ is_enabled: false })}>{t('deliveryDispatch.turnOff')}</button>
        </DispatchDialog>
      )}
      {actions && correctDriver && (
        <DispatchDialog title={t('deliveryDispatch.correct')} onCancel={cancel}>
          <button type="button" className={solidButton()} onClick={() => correct(correctDriver.staff_id, 'at_store')}>{t('deliveryDispatch.correctAtStore')}</button>
          <button type="button" className={solidButton()} onClick={() => correct(correctDriver.staff_id, 'away')}>{t('deliveryDispatch.correctAway')}</button>
        </DispatchDialog>
      )}
      {actions && revokeDevice && (
        <DispatchDialog title={driverNames.get(revokeDevice.staff_id)
          ? t('deliveryDispatch.confirmRevoke', { name: driverNames.get(revokeDevice.staff_id) })
          : t('deliveryDispatch.confirmRevokeUnnamed')} onCancel={cancel}>
          <button type="button" className={solidButton('danger')} onClick={() => revoke(revokeDevice)}>{t('deliveryDispatch.revoke')}</button>
        </DispatchDialog>
      )}
    </section>
  );
}
