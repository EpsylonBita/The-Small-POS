import i18n, { type BackendModule, type i18n as I18n } from 'i18next';
import { initReactI18next } from 'react-i18next';
import en from '../locales/en.bundle';

// Only the fallback is eager. Each loader resolves a file inside the signed
// application, including all overlays. No network or persistent web cache.
const loaders = {
  el: () => import('../locales/el.bundle'),
  de: () => import('../locales/de.bundle'),
  fr: () => import('../locales/fr.bundle'),
  it: () => import('../locales/it.bundle'),
  sq: () => import('../locales/sq.bundle'),
};

const isLazyLanguage = (language: string): language is keyof typeof loaders =>
  Object.prototype.hasOwnProperty.call(loaders, language);

function initialLanguage(): string {
  try {
    const saved = localStorage.getItem('language');
    if (saved && isLazyLanguage(saved)) return saved;
  } catch {
    // The provider will still consult native settings.
  }
  return 'en';
}

// The backend also covers direct changeLanguage calls on external screens.
const bundledBackend: BackendModule = {
  type: 'backend',
  init() {},
  read(language, _namespace, done) {
    if (language === 'en') return done(null, en);
    if (!isLazyLanguage(language)) return done(new Error('Unsupported POS language'), false);
    void loaders[language]().then(({ default: bundle }) => done(null, bundle), error => done(error, false));
  },
};

// changeLanguage itself resolves even on a failed backend read. Load explicitly
// before committing a preference so the caller can roll back a failed change.
export async function prepareLanguage(instance: I18n, language: string): Promise<void> {
  if (!isLazyLanguage(language) || instance.hasResourceBundle(language, 'translation')) return;
  const { default: bundle } = await loaders[language]();
  if (!instance.hasResourceBundle(language, 'translation')) {
    instance.addResourceBundle(language, 'translation', bundle);
  }
}

export const i18nReady = i18n.isInitialized
  ? Promise.resolve()
  : i18n.use(bundledBackend).use(initReactI18next).init({
      resources: { en: { translation: en } },
      partialBundledLanguages: true,
      supportedLngs: ['en', ...Object.keys(loaders)],
      load: 'languageOnly',
      lng: initialLanguage(),
      fallbackLng: 'en',
      interpolation: { escapeValue: false },
      react: { useSuspense: false },
      debug: false,
      initAsync: false,
    }).then(() => undefined);

// Keep <html lang> on the app language. Without it the WebView treats Greek text
// as English: CSS uppercase keeps the tonos ("ΑΥΤΌΜΑΤΕΣ") and screen readers
// use the wrong voice.
export function syncDocumentLanguage(language: string | undefined): void {
  if (typeof document === 'undefined' || !language) return;
  const primary = language.split('-')[0];
  if (document.documentElement.lang !== primary) document.documentElement.lang = primary;
}
syncDocumentLanguage(i18n.language);
i18n.off('languageChanged', syncDocumentLanguage);
i18n.on('languageChanged', syncDocumentLanguage);

export function updateLanguageFromDatabase(settingsService: { getLanguage(): string }): void {
  try {
    const language = settingsService.getLanguage();
    if (language === 'en' || isLazyLanguage(language)) void i18n.changeLanguage(language);
  } catch (error) {
    console.warn('[i18n] Failed to update language from database:', error);
  }
}

export default i18n;
