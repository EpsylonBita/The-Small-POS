import React, { useEffect, useMemo, useRef, useState } from 'react';
import { motion, useReducedMotion } from 'framer-motion';
import { Toaster, toast } from 'react-hot-toast';
import { TOAST_OPTIONS } from '../components/toastOptions';
import { AlertCircle, ArrowLeft, ArrowRight, Check, ChevronDown, ChevronRight, Clipboard, History, LockKeyhole } from 'lucide-react';
import { useI18n } from '../contexts/i18n-context';
import { getBridge, isTauri } from '../../lib';
import { terminalConnectionPaste } from '../../../../shared/utils/terminal-connection-paste';
import appLogo from '../assets/logo-black.png';
import './OnboardingPage.css';
import { decodeConnectionString, looksLikeRawApiKey, normalizeAdminDashboardUrl } from '../utils/connection-code';
import { getErrorMessage } from '../utils/privileged-actions';
import { requireSettingsSuccess } from '../utils/settings-operation';

type SupportedLanguage = 'en' | 'el' | 'de' | 'fr' | 'it' | 'sq';
type ConnectionPhase = 'idle' | 'validating' | 'syncing' | 'complete';

const languages: { code: SupportedLanguage; name: string }[] = [
    { code: 'en', name: 'English' },
    { code: 'el', name: 'Ελληνικά' },
    { code: 'de', name: 'Deutsch' },
    { code: 'fr', name: 'Français' },
    { code: 'it', name: 'Italiano' },
    { code: 'sq', name: 'Shqip' },
];

const RecoveryPanel = React.lazy(() => import('../components/recovery/RecoveryPanel'));

function SetupRecovery() {
    const container = useRef<HTMLDivElement>(null);
    useEffect(() => {
        container.current?.scrollIntoView?.({ block: 'nearest' });
    }, []);
    return <div ref={container}><RecoveryPanel compact /></div>;
}

function SetupEmblem({ connect }: { connect: boolean }) {
    return (
        <svg className="setup-emblem" viewBox={connect ? '0 4 128 88' : '0 0 128 100'} fill="none" aria-hidden="true">
            <defs>
                <linearGradient id="setup-graphite" x1="0" y1="0" x2=".9" y2="1">
                    <stop stopColor="#4b4b50" /><stop offset="1" stopColor="#202024" />
                </linearGradient>
                <linearGradient id="setup-gold" x1="0" y1="0" x2=".68" y2="1">
                    <stop stopColor="#fef9c3" /><stop offset=".54" stopColor="#fde047" /><stop offset="1" stopColor="var(--setup-yellow)" />
                </linearGradient>
            </defs>
            {connect ? (
                <g transform="translate(61 50) rotate(-45)">
                    <path
                        fill="url(#setup-gold)" fillRule="evenodd"
                        d="M-46 -1L-40 -7Q-39 -8 -37 -8H5.5A22 22 0 1 1 5.5 8H-9L-14 13Q-16 15 -18 13L-23 8L-28 13Q-30 15 -32 13L-37 8H-43Q-47 8 -47 4V2Q-47 0 -46 -1Z
                           M32 -6.5a6.5 6.5 0 1 0 0 13a6.5 6.5 0 1 0 0 -13Z"
                    />
                    <path d="M-38 -2H4" stroke="var(--pos-s-yellow-fg)" strokeOpacity=".52" strokeWidth="3" strokeLinecap="round" />
                </g>
            ) : (
                <>
                    <g transform="rotate(-9 48 40)">
                        <path d="M13 26Q13 9 31 9H66Q84 9 84 26V49Q84 65 67 65H42L23 76V64Q13 61 13 49Z" fill="url(#setup-graphite)" stroke="#727278" strokeWidth="1.5"/>
                        <path d="M31 51L42 23H45L56 51M35 42H52" stroke="#f7f7f8" strokeWidth="4.4" strokeLinecap="round" strokeLinejoin="round" />
                    </g>
                    <g transform="rotate(8 82 63)">
                        <path d="M49 49Q49 32 66 32H99Q117 32 117 49V68Q117 82 107 84V95L90 85H66Q49 85 49 68Z" fill="url(#setup-gold)" stroke="#fef9c3" strokeWidth="1.3"/>
                        <path d="M94 49L89 66Q85 73 78 70C70 67 71 52 78 49Q86 46 89 57L92 67Q93 71 97 70" stroke="var(--pos-s-yellow-fg)" strokeWidth="4.5" strokeLinecap="round" strokeLinejoin="round" />
                    </g>
                </>
            )}
        </svg>
    );
}

const OnboardingPage: React.FC = () => {
    const bridge = getBridge();
    const { t, setLanguage, language } = useI18n();
    const reduceMotion = useReducedMotion();
    const [step, setStep] = useState(1);
    const [connectionString, setConnectionString] = useState('');
    const [error, setError] = useState<{ message: string; syncing: boolean; unsyncedQueue?: boolean } | null>(null);
    const [phase, setPhase] = useState<ConnectionPhase>('idle');
    const [savingLanguage, setSavingLanguage] = useState(false);
    const [recoveryOpen, setRecoveryOpen] = useState(false);
    const submitting = useRef(false);
    const stepHeading = useRef<HTMLHeadingElement>(null);
    const errorPanel = useRef<HTMLDivElement>(null);
    const connectionErrorToasts = useRef<string[]>([]);
    const isSubmitting = savingLanguage || phase !== 'idle';
    const decoded = useMemo(() => decodeConnectionString(connectionString), [connectionString]);
    const transition = { duration: reduceMotion ? 0 : 0.18, ease: 'easeOut' as const };
    const entry = reduceMotion ? false : { opacity: 0, y: 6 };
    const inputError = !connectionString.trim() ? null : decoded ? null : looksLikeRawApiKey(connectionString)
        ? t('onboarding.rawApiKeyDetected', { defaultValue: 'This looks like an API key. Copy the full connection code from Admin Dashboard → Branches → POS.' })
        : t('onboarding.invalidConnectionString', { defaultValue: 'This connection code is incomplete or invalid. Copy the full code again from the Admin Dashboard.' });

    useEffect(() => {
        if (step === 2) stepHeading.current?.focus();
    }, [step]);

    useEffect(() => {
        if (error) errorPanel.current?.focus();
    }, [error]);

    useEffect(() => {
        if (phase !== 'complete') return;
        // A renderer reload is sufficient before any authenticated admin session exists.
        const timeout = window.setTimeout(() => window.location.reload(), 1500);
        return () => window.clearTimeout(timeout);
    }, [phase]);

    const handleLanguageSelect = async (lang: SupportedLanguage) => {
        if (submitting.current) return;
        submitting.current = true;
        setSavingLanguage(true);
        setError(null);
        try {
            await setLanguage(lang);
            setStep(2);
        } catch {
            const message = t('errors.saveFailed', { defaultValue: 'Failed to save changes.' });
            setError({ message, syncing: false });
            toast.error(message);
        } finally {
            submitting.current = false;
            setSavingLanguage(false);
        }
    };

    const inputRef = useRef<HTMLTextAreaElement>(null);
    const pasteRequest = useRef(0);
    const [pasting, setPasting] = useState(false);
    const [pasteError, setPasteError] = useState<false | 'empty' | 'busy' | 'denied' | 'failed'>(false);
    const displayNames = useMemo(() => {
        if (typeof Intl.DisplayNames !== 'function') return null;
        try { return new Intl.DisplayNames([language], { type: 'language' }); }
        catch { return null; }
    }, [language]);

    const editCode = (value: string) => {
        ++pasteRequest.current;
        setPasting(false);
        setPasteError(false);
        setConnectionString(terminalConnectionPaste(value));
        setError(null);
    };

    // Use the text delivered by the user's trusted paste action. This also
    // works when the step heading or the Paste button still has focus.
    const onPaste = (event: React.ClipboardEvent<HTMLFormElement>) => {
        if (isSubmitting) return;
        const text = event.clipboardData.getData('text/plain');
        if (!text.trim()) {
            event.preventDefault();
            void pasteCode();
            return;
        }
        const value = terminalConnectionPaste(text.trim());
        // Preserve the normal caret and selection when editing a partial code.
        if (event.target === inputRef.current && !decodeConnectionString(value)) return;
        event.preventDefault();
        editCode(value);
        inputRef.current?.focus();
    };

    // Clipboard access is explicit. Never let a delayed read overwrite a manual
    // edit, a subsequent form submission, or a different screen.
    const pasteCode = async () => {
        if (pasting || submitting.current) return;
        const request = ++pasteRequest.current;
        setPasting(true);
        setPasteError(false);
        setError(null);
        inputRef.current?.focus();
        let issue: 'busy' | 'failed' = 'failed';
        try {
            // WebView2 may not provide clipboard permissions. Native reads are
            // ephemeral and only run in response to this button.
            let text = '';
            if (isTauri()) {
                try { text = await bridge.clipboard.readText(); }
                catch (reason) {
                    if (pasteRequest.current !== request) return;
                    // WebView2 runs with the same OS restrictions. Asking for
                    // browser permission again cannot repair a Windows denial.
                    if (reason === 'Clipboard access denied') {
                        setPasteError('denied');
                        return;
                    }
                    if (reason === 'No text on clipboard') {
                        setPasteError('empty');
                        return;
                    }
                    if (reason === 'Clipboard text is oversized or unterminated' || reason === 'Invalid clipboard text' ||
                        (typeof reason === 'string' && reason.startsWith('Clipboard payload too large'))) {
                        setPasteError('failed');
                        return;
                    }
                    if (reason === 'Clipboard busy') issue = 'busy';
                }
            }
            if (pasteRequest.current !== request || !inputRef.current) return;
            if (!text?.trim()) text = await navigator.clipboard.readText();
            if (pasteRequest.current !== request || !inputRef.current) return;
            if (text?.trim()) setConnectionString(terminalConnectionPaste(text.trim()));
            else setPasteError(issue === 'busy' ? 'busy' : 'empty');
        } catch {
            if (request === pasteRequest.current) setPasteError(issue);
        } finally {
            if (request === pasteRequest.current) {
                setPasting(false);
                inputRef.current?.focus();
            }
        }
    };

    const handleSubmit = async (event: React.FormEvent) => {
        event.preventDefault();
        if (submitting.current || pasting) return;
        submitting.current = true;
        setPasteError(false);
        setError(null);
        let syncing = false;
        let completed = false;
        try {
            if (!decoded) {
                throw new Error(inputError || t('onboarding.validationError', { defaultValue: 'Please enter the connection code.' }));
            }
            setPhase('validating');
            const normalizedAdminUrl = normalizeAdminDashboardUrl(decoded.adminUrl);
            const result = requireSettingsSuccess(await bridge.settings.updateTerminalCredentials({
                terminalId: decoded.terminalId,
                apiKey: decoded.apiKey,
                adminUrl: normalizedAdminUrl,
                adminDashboardUrl: normalizedAdminUrl,
                supabaseUrl: decoded.supabaseUrl,
                supabaseAnonKey: decoded.supabaseAnonKey,
            }));
            if (result?.success !== true) {
                throw new Error(t('onboarding.configureFailed', { defaultValue: 'Unable to connect this terminal.' }));
            }

            syncing = true;
            setPhase('syncing');
            const syncResult = requireSettingsSuccess(await bridge.terminalConfig.syncFromAdmin());
            if (syncResult?.success !== true) {
                throw new Error(t('onboarding.syncFailed', { defaultValue: 'The connection was saved, but settings could not be synced.' }));
            }

            localStorage.setItem('admin_dashboard_url', normalizedAdminUrl);
            localStorage.setItem('pos-terminal-configured', '1');
            completed = true;
            setPhase('complete');
            toast.success(t('onboarding.success', { defaultValue: 'Terminal configured successfully!' }));
        } catch (err: unknown) {
            const nativeError = err as { code?: unknown; message?: unknown } | null;
            const unsyncedQueue = err === 'UNSYNCED_QUEUE' || nativeError?.code === 'UNSYNCED_QUEUE' || nativeError?.message === 'UNSYNCED_QUEUE';
            const message = unsyncedQueue
                ? t('modals.connectionSettings.unsyncedQueue')
                : getErrorMessage(err, t('onboarding.unexpectedError', { defaultValue: 'An unexpected error occurred' }));
            setError({ message, syncing, unsyncedQueue });
            const toastId = toast.error(message);
            if (toastId) connectionErrorToasts.current.push(toastId);
        } finally {
            // Keep the form locked during the brief success/reload transition.
            if (!completed) {
                submitting.current = false;
                setPhase('idle');
            }
        }
    };

    const errorContent = error && (
        <div ref={errorPanel} id="onboarding-error" role="alert" tabIndex={-1}
            className="flex gap-3 rounded-2xl border border-(--pos-s-bad) bg-(--pos-s-bad-bg) p-4 text-sm text-red-800 dark:text-red-200 outline-hidden focus-visible:ring-2 focus-visible:ring-red-300">
            <AlertCircle className="mt-0.5 h-5 w-5 shrink-0" aria-hidden="true" />
            <div className="min-w-0">
                <p className="wrap-break-word font-medium">{error.message}</p>
                {step === 2 && !error.unsyncedQueue && <p className="mt-1 text-red-800 dark:text-red-200">{error.syncing
                    ? t('onboarding.syncRetryHint', { defaultValue: 'Check your internet connection and try again to finish syncing.' })
                    : t('onboarding.retryHint', { defaultValue: 'Check your internet connection and confirm the code is current, then try again.' })}</p>}
            </div>
        </div>
    );

    const backToLanguage = () => {
        for (const id of connectionErrorToasts.current) toast.remove(id);
        connectionErrorToasts.current = [];
        ++pasteRequest.current;
        setPasting(false);
        setPasteError(false);
        setError(null);
        setStep(1);
    };
    const currentStep = t('onboarding.step', { defaultValue: 'Step {{current}} of {{total}}', current: step, total: 2 });
    const pasteMessage = () => {
        switch (pasteError) {
            case 'empty': return t('onboarding.pasteEmpty', { defaultValue: 'The clipboard has no text. Copy the connection code and try again.' });
            case 'busy': return t('onboarding.pasteBusy', { defaultValue: 'Windows couldn’t open the clipboard. Try Ctrl+V in the field.' });
            case 'denied': return t('onboarding.pasteDenied', { defaultValue: 'Windows blocked clipboard access. Open the POS from your Windows account and try again.' });
            default: return t('onboarding.pasteFailed', { defaultValue: 'Could not paste. Use Ctrl+V or enter the code manually.' });
        }
    };
    const inProgress = phase === 'validating' || phase === 'syncing';
    const press = reduceMotion ? undefined : { scale: 0.978 };

    return (
        <div className="dark pos-setup modern-scrollbar flex h-full min-h-0 flex-col items-center overflow-y-auto text-zinc-100">
            <header className="setup-top">
                <div className="setup-brand flex items-center gap-2.5">
                    <img src={appLogo} width={40} height={40} alt="" draggable={false} />
                    The Small
                </div>
                <div className="setup-meter" aria-live="polite">
                    <span className="mr-2">{currentStep}</span>
                    <i aria-hidden="true" data-active="true" />
                    <i aria-hidden="true" data-active={step === 2} />
                </div>
            </header>

            <main className="setup-stage my-auto">
                <motion.div key={phase === 'complete' ? 'complete' : step}
                    initial={entry} animate={{ opacity: 1, y: 0 }} transition={transition}>
                    {step === 1 && (
                        <section aria-labelledby="onboarding-language-heading" aria-busy={savingLanguage}>
                            <SetupEmblem connect={false} />
                            <h1 id="onboarding-language-heading" className="setup-heading">
                                {t('onboarding.selectLanguage', { defaultValue: 'Choose your language' })}
                            </h1>
                            <p className="setup-caption">
                                {t('onboarding.languageHelp', { defaultValue: 'You can change it later in Settings.' })}
                            </p>
                            <div className="setup-languages">
                                {languages.map(option => {
                                    const selected = language === option.code;
                                    return (
                                        <motion.button key={option.code} type="button" lang={option.code} aria-label={option.name}
                                            aria-pressed={selected} onClick={() => void handleLanguageSelect(option.code)}
                                            disabled={isSubmitting} whileTap={press} transition={transition} className="setup-choice">
                                            <span className="min-w-0">
                                                <strong lang={option.code}>{option.name}</strong>
                                                <small aria-hidden="true">{selected
                                                    ? t('onboarding.languageSelected', { defaultValue: 'Selected' })
                                                    : displayNames?.of(option.code)}</small>
                                            </span>
                                            <span aria-hidden="true" className="setup-choice-trail">
                                                {selected ? <ArrowRight size={19} strokeWidth={2.3} /> : <ChevronRight size={21} />}
                                            </span>
                                        </motion.button>
                                    );
                                })}
                            </div>
                            {errorContent}
                        </section>
                    )}

                    {step === 2 && phase !== 'complete' && (
                        <form onSubmit={handleSubmit} onPaste={onPaste} noValidate className="setup-form" aria-busy={isSubmitting}>
                            <SetupEmblem connect />
                            <h1 ref={stepHeading} tabIndex={-1} className="setup-heading outline-none">
                                {t('onboarding.connectionTitle', { defaultValue: 'Connect your terminal' })}
                            </h1>
                            <p className="setup-caption" id="onboarding-code-help">
                                {t('onboarding.connectionStringHelp', { defaultValue: 'Copy the code from Admin Dashboard → Branches → POS.' })}
                            </p>
                            <label htmlFor="onboarding-connection-code" className="mb-2 mt-6 block text-sm font-medium text-zinc-200">
                                {t('onboarding.connectionString', { defaultValue: 'Connection code' })}
                            </label>
                            <div className="setup-field">
                                <textarea id="onboarding-connection-code" ref={inputRef} value={connectionString} rows={2}
                                    disabled={isSubmitting} className="setup-code modern-scrollbar"
                                    onChange={event => editCode(event.target.value)}
                                    aria-invalid={Boolean(inputError || (error && !decoded))}
                                    aria-describedby={['onboarding-code-help', 'onboarding-private',
                                        inputError && !error && 'onboarding-code-invalid', error && 'onboarding-error',
                                        pasteError && 'onboarding-paste-failed'].filter(Boolean).join(' ')}
                                    autoComplete="off" autoCapitalize="none" spellCheck={false}
                                    placeholder={t('onboarding.connectionStringPlaceholder', { defaultValue: 'Paste your code here' })} />
                                <button type="button" onClick={() => void pasteCode()} disabled={pasting || isSubmitting}
                                    className="setup-paste" aria-busy={pasting}>
                                    <Clipboard size={16} aria-hidden="true" />
                                    {t('onboarding.paste', { defaultValue: 'Paste' })}
                                </button>
                            </div>
                            {pasteError && <p id="onboarding-paste-failed" role="alert" className="mt-3 text-sm text-amber-200">
                                {pasteMessage()}
                            </p>}
                            {inputError && !error && <p id="onboarding-code-invalid" role="status" className="mt-3 flex items-start gap-2 text-sm text-amber-200">
                                <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />{inputError}
                            </p>}
                            {decoded && (
                                <aside className="mt-4 rounded-2xl border border-zinc-800 bg-zinc-900 px-4 py-3"
                                    aria-label={t('onboarding.previewTitle', { defaultValue: 'Review your connection' })}>
                                    <p aria-live="polite" className="flex items-center gap-2 text-sm font-medium text-(--pos-s-warn-ink)">
                                        <Check size={16} aria-hidden="true" />{t('onboarding.codeReady', { defaultValue: 'Code ready' })}
                                    </p>
                                    <dl className="mt-2 grid grid-cols-1 gap-3 text-sm sm:grid-cols-2">
                                        <div>
                                            <dt className="text-zinc-400">{t('onboarding.terminalLabel', { defaultValue: 'Terminal' })}</dt>
                                            <dd className="mt-0.5 break-all font-mono">{decoded.terminalId}</dd>
                                        </div>
                                        <div>
                                            <dt className="text-zinc-400">{t('onboarding.serverLabel', { defaultValue: 'Admin server' })}</dt>
                                            <dd className="mt-0.5 break-all">{new URL(normalizeAdminDashboardUrl(decoded.adminUrl)).origin}</dd>
                                        </div>
                                    </dl>
                                </aside>
                            )}
                            <p id="onboarding-private" className="mt-3 flex items-start gap-2 text-sm text-zinc-400">
                                <LockKeyhole size={15} className="mt-0.5 shrink-0" aria-hidden="true" />
                                {t('onboarding.privacyHint', { defaultValue: 'Keep this code private.' })}
                            </p>
                            {errorContent}
                            <div className="mt-6 flex flex-wrap items-center gap-3">
                                <motion.button type="button" onClick={backToLanguage} disabled={isSubmitting}
                                    whileTap={press} transition={transition} className="setup-back">
                                    <ArrowLeft size={18} aria-hidden="true" />{t('common.back', { defaultValue: 'Back' })}
                                </motion.button>
                                <motion.button type="submit" disabled={isSubmitting || pasting}
                                    whileTap={press} transition={transition} className="setup-submit">
                                    {inProgress ? (
                                        <span role="status" aria-live="polite">{phase === 'validating'
                                            ? t('onboarding.validating', { defaultValue: 'Checking connection…' })
                                            : t('onboarding.syncing', { defaultValue: 'Syncing terminal settings…' })}</span>
                                    ) : <>{t('onboarding.connect', { defaultValue: 'Connect & Sync' })}<ArrowRight size={19} aria-hidden="true" /></>}
                                </motion.button>
                            </div>
                        </form>
                    )}

                    {phase === 'complete' && (
                        <section role="status" aria-live="polite" className="text-center">
                            <motion.div initial={reduceMotion ? false : { scale: 0.84, opacity: 0 }}
                                animate={{ scale: 1, opacity: 1 }} transition={transition}
                                className="mx-auto mb-6 grid h-20 w-20 place-items-center rounded-full bg-yellow-400 text-zinc-950">
                                <Check size={42} strokeWidth={2.5} aria-hidden="true" />
                            </motion.div>
                            <h1 className="setup-heading">{t('onboarding.ready', { defaultValue: 'Your terminal is ready' })}</h1>
                            <p className="setup-caption">{t('onboarding.opening', { defaultValue: 'Opening your POS.' })}</p>
                        </section>
                    )}
                </motion.div>
            </main>

            {phase !== 'complete' && (
                <section className="setup-recovery">
                    <div className="flex justify-center">
                        <button type="button" aria-expanded={recoveryOpen} aria-controls="onboarding-recovery"
                            disabled={isSubmitting} onClick={() => setRecoveryOpen(open => !open)} className="setup-restore">
                            <History size={18} aria-hidden="true" />
                            {t('onboarding.recoveryTitle', { defaultValue: 'Restore an existing terminal' })}
                            <motion.span animate={{ rotate: recoveryOpen ? 180 : 0 }} transition={transition}>
                                <ChevronDown size={16} aria-hidden="true" />
                            </motion.span>
                        </button>
                    </div>
                    <div id="onboarding-recovery" hidden={!recoveryOpen}>
                        {recoveryOpen && (
                            <fieldset disabled={isSubmitting} className="mt-3 min-w-0 rounded-2xl border border-zinc-800 bg-zinc-900 p-4 sm:p-6">
                                <React.Suspense fallback={<div role="status">{t('app.loading', { defaultValue: 'Loading…' })}</div>}>
                                    <SetupRecovery />
                                </React.Suspense>
                            </fieldset>
                        )}
                    </div>
                </section>
            )}
            <Toaster position="top-center" containerStyle={{ zIndex: 2147483647 }} toastOptions={TOAST_OPTIONS} />
        </div>
    );
};

export default OnboardingPage;
