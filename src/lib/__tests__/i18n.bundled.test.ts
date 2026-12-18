import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

beforeEach(() => {
  // Simulate a new WebView. Resetting application modules alone leaves the
  // external package's initialized singleton alive between startup scenarios.
  vi.doMock('i18next', async original => {
    const actual = await original<typeof import('i18next')>();
    return { ...actual, default: actual.createInstance() };
  });
});

afterEach(() => {
  localStorage.removeItem('language');
  vi.doUnmock('i18next');
  vi.resetModules();
});

describe('offline dictionaries', () => {
  it('keeps only English and the requested locale at startup, including the support and report overlays', async () => {
    localStorage.setItem('language', 'el');
    const { default: instance, i18nReady, prepareLanguage } = await import('../i18n');
    await i18nReady;
    expect(Object.keys(instance.store.data).sort()).toEqual(['el', 'en']);
    expect(instance.t('reports.period.sinceLastZ')).not.toBe('reports.period.sinceLastZ');
    expect(instance.getResource('el', 'translation', 'support.actions.refreshStatus')).toBeTruthy();
    await prepareLanguage(instance, 'fr');
    expect(instance.language).toBe('el');
    await instance.changeLanguage('fr');
    expect(instance.t('reports.period.sinceLastZ')).not.toBe('reports.period.sinceLastZ');
    await instance.changeLanguage('sq');
    expect(instance.t('reports.period.sinceLastZ')).not.toBe('reports.period.sinceLastZ');
    expect(Object.keys(instance.store.data).sort()).toEqual(['el', 'en', 'fr', 'sq']);
    expect(document.documentElement.lang).toBe('sq');
  }, 20_000);

  it('does not attempt arbitrary module names from local storage', async () => {
    localStorage.setItem('language', 'constructor');
    const { default: instance, i18nReady } = await import('../i18n');
    await i18nReady;
    expect(instance.language).toBe('en');
    expect(Object.keys(instance.store.data)).toEqual(['en']);
  });
});
