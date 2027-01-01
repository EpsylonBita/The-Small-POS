import { beforeEach, describe, expect, it, vi } from 'vitest';
import { loadTwintManualConfiguration, configuredStoreCurrency, storeHasTwint } from '../TwintManualQrService';
import { forgetStore, learnStorePlugins, observePluginRevision, rememberStoreModules, rememberStorePlugins, storeScope } from '../store-acquisitions';
const mocks = vi.hoisted(() => ({ fetch: vi.fn(), settings: vi.fn(), scope: { organizationId: 'org-a', branchId: '11111111-1111-4111-8111-111111111111', terminalId: 'terminal-a' } }));
vi.mock('../../../lib', () => ({ getBridge: () => ({ adminApi: { fetchFromAdmin: mocks.fetch }, terminalConfig: { getSettings: mocks.settings } }) }));
vi.mock('../terminal-credentials', () => ({ getCachedTerminalCredentials: () => mocks.scope }));
const qr = 'data:image/png;base64,iVBORw0KGgo=';
const integration = () => ({ provider:'twint', plugin_id:'twint', branch_id:mocks.scope.branchId, is_purchased:true, is_enabled:true,
 settings:{environment:'production'}, payment_setup:{ integration_mode:'static_qr_manual', configuration_state:'manual_ready', reason_code:'TWINT_MANUAL_QR_READY',transport_ready:false,manual_confirmation_ready:true,currency:'CHF',qr_image_data:qr } });
const currencySettings = () => ({
 'terminal.branch_id': mocks.scope.branchId,
 'restaurant.store_currency_available': 'true',
 'restaurant.store_currency_source': 'branch_country',
 'restaurant.store_currency_branch_id': mocks.scope.branchId,
 'restaurant.currency': 'CHF',
 'organization.currency': 'EUR',
});
beforeEach(() => { mocks.scope.organizationId='org-a'; mocks.settings.mockResolvedValue(currencySettings()); mocks.fetch.mockResolvedValue({success:true,meta:{source:'remote'},data:{integrations:[integration()]}}); });
describe('Fresh TWINT manual eligibility', () => {
 it('accepts exactly the current entitled production branch and configured CHF', async () => { expect(await loadTwintManualConfiguration()).toEqual({qrImageData:qr,currency:'CHF',scope:`org-a|${mocks.scope.branchId}|terminal-a`}); });
 it.each(['unpurchased','disabled','test','foreign branch','Worldline','bad image','automatic mode'])('refuses %s configuration', async mode => {
  const item=integration();
  if(mode==='unpurchased') item.is_purchased=false;
  if(mode==='disabled') item.is_enabled=false;
  if(mode==='test') item.settings.environment='test';
  if(mode==='foreign branch') item.branch_id='22222222-2222-4222-8222-222222222222';
  if(mode==='Worldline') { item.provider='worldline_terminals'; item.plugin_id='worldline_terminals'; }
  if(mode==='bad image') item.payment_setup.qr_image_data='data:image/svg+xml;base64,PHN2Zz4=';
  if(mode==='automatic mode') item.payment_setup.integration_mode='worldline_terminal';
  mocks.fetch.mockResolvedValue({success:true,meta:{source:'remote'},data:{integrations:[item]}});
  expect(await loadTwintManualConfiguration()).toBeNull();
 });
 it.each(['cache','missing source','network','currency'])('fails closed after %s', async reason => {
  if(reason==='cache') mocks.fetch.mockResolvedValue({success:true,meta:{source:'cache',offlineFallback:true},data:{integrations:[integration()]}});
  if(reason==='missing source') mocks.fetch.mockResolvedValue({success:true,data:{integrations:[integration()]}});
  if(reason==='network') mocks.fetch.mockRejectedValue(new Error('network'));
  if(reason==='currency') mocks.settings.mockResolvedValue({'organization.currency':'EUR'});
  expect(await loadTwintManualConfiguration()).toBeNull();
 });
 it('asks the server nothing in a store that does not trade in CHF', async () => {
  mocks.settings.mockResolvedValue({ ...currencySettings(), 'restaurant.currency': 'EUR' });
  expect(await loadTwintManualConfiguration()).toBeNull();
  expect(mocks.fetch).not.toHaveBeenCalled();
 });
 it('drops a response from the previous organization', async () => {
  mocks.fetch.mockImplementation(async () => { mocks.scope.organizationId='org-b'; return {success:true,meta:{source:'remote'},data:{integrations:[integration()]}}; });
  expect(await loadTwintManualConfiguration()).toBeNull();
 });
 it('requires authoritative store country metadata and ignores stale organization currency', () => { expect(configuredStoreCurrency(currencySettings())).toBe('CHF'); expect(configuredStoreCurrency({'organization.currency':'EUR','terminal.currency':'CHF'})).toBeNull(); expect(configuredStoreCurrency({ ...currencySettings(), 'restaurant.store_currency_available': 'false' })).toBeNull(); });
});
// Founder, 07/12/2026: the till learns at start which plugins its store has and asks nothing about the others.
describe('What the till learned at start about TWINT', () => {
 it('knows of no TWINT before the start has answered', () => { expect(storeHasTwint()).toBe(false); });
 it('knows TWINT when this store has bought and enabled it', () => { rememberStorePlugins([integration()]); expect(storeHasTwint()).toBe(true); });
 it.each([['not bought',{is_purchased:false}],['switched off',{is_enabled:false}],['another plugin',{plugin_id:'efood',provider:'efood'}]])('knows no TWINT from one that is %s', (_, change) => {
  rememberStorePlugins([integration()]); rememberStorePlugins([{ ...integration(), ...change }]); expect(storeHasTwint()).toBe(false);
 });
 it('carries nothing over to another store', () => {
  rememberStorePlugins([integration()]); mocks.scope.organizationId='org-b'; expect(storeHasTwint()).toBe(false);
 });
});

it('drops an in-flight QR after a dashboard route change', async () => {
  localStorage.setItem('admin_dashboard_url', 'route-a');
  mocks.fetch.mockImplementation(async () => {
    localStorage.setItem('admin_dashboard_url', 'route-b');
    return {success:true,meta:{source:'remote'},data:{integrations:[integration()]}};
  });
  expect(await loadTwintManualConfiguration()).toBeNull();
});

it.each([true, false])('uses the verified startup QR without a payment read when heartbeat comes first = %s', async heartbeatFirst => {
  forgetStore();
  rememberStoreModules([{ module_id: 'plugin_integrations' }]);
  const observe = (revision: string) => observePluginRevision(storeScope(), revision);
  const answer = (item: ReturnType<typeof integration>) => ({
    success: true, meta: { source: 'remote' }, data: { success: true, integrations: [item] },
  });
  mocks.fetch.mockClear().mockResolvedValue(answer(integration()));
  if (heartbeatFirst) await observe('A');
  await learnStorePlugins();
  const current = integration();
  current.payment_setup.qr_image_data = 'data:image/png;base64,iVBORw0KGgoAAA==';
  if (!heartbeatFirst) {
    mocks.fetch.mockResolvedValue(answer(current));
    await observe('A');
  }
  await observe('A');
  expect((await loadTwintManualConfiguration())?.qrImageData).toBe(heartbeatFirst ? qr : current.payment_setup.qr_image_data);
  expect(mocks.fetch).toHaveBeenCalledTimes(heartbeatFirst ? 1 : 2);
  mocks.fetch.mockRejectedValueOnce(new Error('offline'));
  await observe('B');
  expect(await loadTwintManualConfiguration()).toBeNull();
  const replacement = integration();
  replacement.payment_setup.qr_image_data = 'data:image/png;base64,iVBORw0KGgoAAA==';
  mocks.fetch.mockResolvedValue(answer(replacement));
  await observe('B');
  expect((await loadTwintManualConfiguration())?.qrImageData).toBe(replacement.payment_setup.qr_image_data);
  expect(mocks.fetch).toHaveBeenCalledTimes(heartbeatFirst ? 3 : 4);
  forgetStore();
});

it('retires an integrations read already in flight at the first revision', async () => {
  forgetStore();
  rememberStoreModules([{ module_id: 'plugin_integrations' }]);
  const answer = (item: ReturnType<typeof integration>) => ({
    success: true, meta: { source: 'remote' }, data: { success: true, integrations: [item] },
  });
  let finish!: () => void;
  const replacement = integration();
  replacement.payment_setup.qr_image_data = 'data:image/png;base64,iVBORw0KGgoAAA==';
  mocks.fetch.mockImplementationOnce(() => new Promise(resolve => { finish = () => resolve(answer(integration())); }))
    .mockResolvedValue(answer(replacement));
  const startup = learnStorePlugins();
  await observePluginRevision(storeScope(), 'B');
  finish();
  await startup;
  expect((await loadTwintManualConfiguration())?.qrImageData).toBe(replacement.payment_setup.qr_image_data);
  expect(mocks.fetch).toHaveBeenCalledTimes(2);
  forgetStore();
});

it('keeps an explicit unversioned heartbeat from adding a payment read', async () => {
  forgetStore();
  rememberStoreModules([{ module_id: 'plugin_integrations' }]);
  mocks.fetch.mockResolvedValue({ success: true, meta: { source: 'remote' },
    data: { success: true, integrations: [integration()] } });
  await learnStorePlugins();
  await observePluginRevision(storeScope(), null);
  expect((await loadTwintManualConfiguration())?.qrImageData).toBe(qr);
  expect(mocks.fetch).toHaveBeenCalledTimes(1);
  forgetStore();
});

it('retires the older server read when a version arrives during payment setup', async () => {
  forgetStore();
  mocks.fetch.mockImplementationOnce(async () => {
    await observePluginRevision(storeScope(), 'new');
    return { success: true, meta: { source: 'remote' }, data: { integrations: [integration()] } };
  });
  expect(await loadTwintManualConfiguration()).toBeNull();
  forgetStore();
});
