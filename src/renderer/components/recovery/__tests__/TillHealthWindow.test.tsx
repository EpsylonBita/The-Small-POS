import React from 'react';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { I18nextProvider } from 'react-i18next';
import { afterEach, describe, expect, it, vi } from 'vitest';
import i18n from '../../../../lib/i18n';
import { TillHealthWindow } from '../TillHealthWindow';
import { buildSyncRecoveryIssues } from '../sync-recovery-issues';
import {
  buildTillHealthCards, tillHealthHeadline, tillHealthReportStatus, tillHealthState, tillHealthTone,
} from '../till-health-model';
import { CORRECTION_ROW, OFFICIAL_REFUSAL, ORDER_ID, OTHER_ORDER, OTHER_ROW, CHECKED, healthy, correctionHealth, fixtures, refusedHealth, refusedRow, tillHealthFixture } from './till-health-fixtures';

const actions = () => ({
  onClose: vi.fn(), onRefresh: vi.fn(), onAskSupport: vi.fn(),
  onCardAction: vi.fn(), onDismissSolved: vi.fn(),
});

afterEach(async () => {
  cleanup();
  await i18n.changeLanguage('en');
});

describe('Payment waiting for its order', () => {
  const time = '2026-12-17T22:12:48.000Z';
  const start = Date.parse(time);
  const waiting = {
    entityType: 'payment', entityId: 'pay-1', paymentId: 'pay-1', orderId: ORDER_ID,
    reasonCode: 'order_payment_waiting_parent', suggestedFix: 'repair_waiting_parent_payments',
    syncState: 'waiting_parent', queueStatus: null, parentSyncState: 'pending',
    parentHasRemoteIdentity: false, createdAt: '2026-12-17 22:12:48', updatedAt: time,
  };
  const queued = { ...refusedRow(), tableName: 'payments', recordId: 'pay-1', status: 'pending' as const,
    moduleType: 'payment', operation: 'INSERT' as const, errorMessage: null, attempts: 0, createdAt: time };
  const snapshot = (patch: Partial<import('../../../../lib').SyncFinancialIntegrityIssue> = {},
    row: import('../../../../../../shared/pos/sync-queue-types').SyncQueueItem = queued) => buildSyncRecoveryIssues({
    systemHealth: healthy, integrity: { valid: false, issues: [{ ...waiting, ...patch }] }, parityItems: [row],
  });
  const cards = (result: ReturnType<typeof snapshot>, printerNeedsAttention = false) =>
    buildTillHealthCards({ issues: result.issues, attempts: [], problem: 'ready', canSend: false, printerNeedsAttention });

  afterEach(() => vi.restoreAllMocks());

  it('keeps the diagnostic and the real printer card, and ages a SQLite UTC wait from creation even after a retry', () => {
    const now = vi.spyOn(Date, 'now').mockReturnValue(start + 28_000);
    const result = snapshot();
    expect(result.counts).toEqual({ total: 1, blocking: 0, recovering: 1 });
    expect(cards(result)).toEqual([]);
    expect(cards(result, true).map(card => card.family)).toEqual(['printer']);
    now.mockReturnValue(start + 599_999);
    expect(cards(result)).toEqual([]);
    now.mockReturnValue(start + 600_000);
    expect(cards(result)[0]?.family).toBe('paymentWaiting');
    const delayed = snapshot({ updatedAt: new Date(Date.now()).toISOString() });
    expect(delayed.issues[0].status).toBe('blocking');
    expect(cards(delayed)[0]?.family).toBe('paymentWaiting');
  });

  it('recognizes an in-flight order update after the first upload', () => {
    vi.spyOn(Date, 'now').mockReturnValue(start + 5000);
    const patch = { parentHasRemoteIdentity: true, parentSyncState: 'synced' };
    expect(cards(snapshot({ ...patch, lastError: 'Waiting for parent order update sync' }))).toEqual([]);
    expect(cards(snapshot(patch))).toHaveLength(1);
  });

  it.each([
    { queueStatus: 'failed' }, { queueStatus: 'conflict' }, { parentSyncState: 'failed' },
    { parentSyncState: null }, { lastError: 'Order not yet synced: refused' },
    { createdAt: 'unavailable' }, { createdAt: new Date(start + 60_000).toISOString() },
  ])('keeps anomalous or uncertain evidence visible immediately %j', patch => {
    vi.spyOn(Date, 'now').mockReturnValue(start + 2000);
    expect(cards(snapshot(patch))[0]?.family).toBe('paymentWaiting');
  });

  it('cannot cover a simultaneous refusal for the same payment', () => {
    vi.spyOn(Date, 'now').mockReturnValue(start + 2000);
    const conflicted = cards(snapshot({}, { ...queued, status: 'conflict', errorMessage: OFFICIAL_REFUSAL }));
    expect(conflicted.some(card => card.issue?.status === 'blocking')).toBe(true);
    expect(conflicted.some(card => card.family === 'paymentWaiting')).toBe(true);
  });
});

describe('Till health window', () => {
  it('does not report a healthy till when repair data pauses automatic backups', async () => {
    await act(async () => { await i18n.changeLanguage('en'); });
    const cards = buildTillHealthCards({ issues: [], attempts: [], problem: 'ready',
      printerNeedsAttention: false, canSend: false, recoveryBackupsPaused: true });
    const state = tillHealthState({ cards, availability: 'ready', online: true, supportUnavailable: false });
    expect(state).not.toBe('ok');
    render(<I18nextProvider i18n={i18n}>
      <TillHealthWindow {...tillHealthFixture('ok')} {...actions()} state={state} cards={cards} support={null} />
    </I18nextProvider>);
    expect(screen.getByRole('heading', { name: 'Backups are paused' })).toBeVisible();
    expect(screen.getByText(/Ask your manager to contact support/)).toBeVisible();
  });

  it.each(fixtures.flatMap(state => ['el', 'en'].map(language => ({ state, language }))))('renders $state in $language without technical copy outside support', async ({ state, language }) => {
    await act(async () => { await i18n.changeLanguage(language); });
    const callbacks = actions();
    render(<I18nextProvider i18n={i18n}>
      <TillHealthWindow {...tillHealthFixture(state)} {...callbacks}
        support={<code>{OFFICIAL_REFUSAL} {CORRECTION_ROW} {OTHER_ORDER}</code>} />
    </I18nextProvider>);
    const dialog = screen.getByRole('dialog', { name: i18n.t('tillHealth.title') });
    expect(dialog).toHaveAttribute('data-health-state', state);
    expect(screen.getByRole('heading', { name: i18n.t(`tillHealth.states.${state}.title`) })).toBeVisible();
    expect(within(dialog).getByRole('button', { name: i18n.t('tillHealth.action.recheck') })).toBeVisible();
    expect(within(dialog).getAllByTestId(/^health-service-/)).toHaveLength(6);
    const support = screen.getByRole('button', { name: new RegExp(i18n.t('tillHealth.support.title')) });
    expect(support).toHaveAttribute('aria-expanded', 'false');
    const forbidden = /\b(?:server|sync|queue|conflict|recovery|retry)\b|διακομιστ|συγχρονισ|\bουρ[άα]|σύγκρουσ|ανάκτησ|[A-Z0-9]+(?:_[A-Z0-9]+){2,}|[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}/iu;
    const staffContent = () => {
      const view = dialog.cloneNode(true) as Element;
      view.querySelector('.till-health-support-content')?.remove();
      view.querySelector('[data-testid="health-service-sync"]')?.remove();
      return view.textContent;
    };
    expect(staffContent()).not.toMatch(forbidden);
    if (state === 'support') {
      const card = within(dialog).getByTestId('till-health-card');
      expect(within(card).getAllByRole('button')).toHaveLength(1);
      expect(within(card).queryByRole('button', { name: i18n.t('tillHealth.action.saveAgain') })).toBeNull();
      fireEvent.click(within(card).getByRole('button', { name: i18n.t('tillHealth.action.askSupport') }));
      expect(callbacks.onAskSupport).toHaveBeenCalledOnce();
    } else {
      fireEvent.click(support);
    }
    expect(support).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByText(new RegExp(OFFICIAL_REFUSAL))).toBeVisible();
    expect(staffContent()).not.toMatch(forbidden);
  });

  it.each([
    ['el', 1, false, 'Συγχρονισμός', '1 αλλαγή δεν συγχρονίστηκε'],
    ['el', 3, false, 'Συγχρονισμός', '3 αλλαγές δεν συγχρονίστηκαν'],
    ['en', 1, false, 'Sync', '1 change not synced'],
    ['en', 3, false, 'Sync', '3 changes not synced'],
    ['el', 1, true, 'Συγχρονισμός', 'Συγχρονίζεται…'],
    ['el', 0, false, 'Συγχρονισμός', 'Δεν ολοκληρώθηκε ο συγχρονισμός'],
  ] as const)('names the sync row for %s with %i failed changes (running: %s)', async (language, count, syncing, title, status) => {
    await act(async () => { await i18n.changeLanguage(language); });
    const fixture = tillHealthFixture('ok');
    render(<I18nextProvider i18n={i18n}>
      <TillHealthWindow {...fixture} {...actions()}
        services={{ ...fixture.services, sync: 'failed' }} syncInProgress={syncing} unsyncedChangeCount={count} />
    </I18nextProvider>);
    const row = within(screen.getByTestId('health-service-sync'));
    expect(row.getByText(title)).toBeVisible();
    expect(row.getByText(status)).toBeVisible();
  });

  it('says a check is in progress only until the first check has answered', () => {
    // A first check that is still running has not failed, so it is not "stale" to staff.
    expect(tillHealthHeadline('stale', 'loading', null)).toBe('loading');
    expect(tillHealthTone('loading')).toBe('neutral');
    // A read that failed, an aged one, and a re-check after a good one keep the state's own words.
    expect(tillHealthHeadline('stale', 'unavailable', null)).toBe('stale');
    expect(tillHealthHeadline('stale', 'stale', CHECKED)).toBe('stale');
    expect(tillHealthHeadline('stale', 'loading', CHECKED)).toBe('stale');
    expect(tillHealthHeadline('ok', 'ready', CHECKED)).toBe('ok');
    expect(tillHealthTone('stale')).toBe('warn');
  });

  it.each(['el', 'en', 'de', 'fr', 'it', 'sq'])('gives the first check its own title in %s, in the calm tone', async language => {
    await act(async () => { await i18n.changeLanguage(language); });
    render(<I18nextProvider i18n={i18n}>
      <TillHealthWindow {...tillHealthFixture('stale')} availability="loading" lastChecked={null} cards={[]} {...actions()} support={null} />
    </I18nextProvider>);
    const title = i18n.t('tillHealth.states.loading.title');
    expect(title).not.toMatch(/^tillHealth\./);
    expect(title).not.toBe(i18n.t('tillHealth.states.stale.title'));
    expect(screen.getByRole('heading', { name: title })).toHaveAttribute('data-health-tone', 'neutral');
    expect(screen.queryByText(i18n.t('tillHealth.states.stale.title'))).toBeNull();
    expect(screen.getByText(i18n.t('tillHealth.states.loading.detail'))).toBeVisible();
    // The re-check button is not the one yellow action while the first check runs.
    expect(screen.getByRole('button', { name: i18n.t('tillHealth.action.recheck') }).className).not.toMatch(/pos-raised--yellow/);
  });

  it('uses business-event identity to collapse three collectors and retain two distinct incidents', () => {
    const shared = refusedRow();
    const systemHealth = refusedHealth([shared]);
    const first = buildSyncRecoveryIssues({ systemHealth, lastParitySync: systemHealth.lastParitySync, parityItems: [shared] }).issues;
    expect(first).toHaveLength(1);
    expect(first[0].collectorIssueIds).toEqual(expect.arrayContaining([
      expect.stringContaining('parity-module'), expect.stringContaining('parity-processor'),
    ]));
    const second = refusedRow(CORRECTION_ROW, ORDER_ID);
    const issues = buildSyncRecoveryIssues({ systemHealth: refusedHealth([shared, second]), parityItems: [shared, second] }).issues;
    expect(issues.map(issue => issue.businessEventKey)).toEqual([`parity_sync_queue:${OTHER_ROW}`, `parity_sync_queue:${CORRECTION_ROW}`]);
    const input = { attempts: [], problem: 'ready' as const, printerNeedsAttention: false, canSend: false };
    expect(buildTillHealthCards({ ...input, issues: first })).toHaveLength(1);
    expect(buildTillHealthCards({ ...input, issues })).toHaveLength(2);
  });

  it('puts the known decision before a refusal and puts an explicitly opened order first', () => {
    const issues = buildSyncRecoveryIssues({
      systemHealth: { ...refusedHealth(), orderNotices: correctionHealth.orderNotices }, parityItems: [refusedRow()],
    }).issues;
    const input = { issues, attempts: [], problem: 'ready' as const, printerNeedsAttention: false, canSend: false };
    expect(buildTillHealthCards(input)[0].issue?.orderId).toBe(ORDER_ID);
    const cards = buildTillHealthCards({ ...input, focus: { orderId: OTHER_ORDER } });
    expect(cards[0].issue?.orderId).toBe(OTHER_ORDER);
    render(<TillHealthWindow {...tillHealthFixture('issue')} {...actions()} cards={cards} focusKey={OTHER_ORDER} supportFlowOpen={false} support={<p>{OFFICIAL_REFUSAL}</p>} />);
    expect(screen.getAllByTestId('till-health-card')[0]).toHaveTextContent('#00092');
    expect(screen.queryByText(OFFICIAL_REFUSAL)).not.toBeInTheDocument();
  });

  it.each([
    [{ result: { success: true, bundleStored: true, incidentId: 'receipt' }, at: CHECKED }, 'sent'],
    [{ result: { success: true, bundleStored: true, incidentId: 'receipt' }, at: CHECKED, automatic: true }, 'automatic'],
    [{ result: { success: false, localPrepared: true, path: 'C:/test/report.zip' }, at: CHECKED }, 'local'],
    [{ result: { success: true, bundleStored: true }, at: CHECKED }, 'failed'],
    [{ result: { success: false }, at: CHECKED }, 'failed'],
  ] as const)('checks the receipt before describing the last report as %j', (report, expected) => {
    expect(tillHealthReportStatus(report)).toBe(expected);
  });
});
