import React, { useRef, useState } from 'react';
import { ArrowLeft, ArrowRight, Check, Delete, Keyboard, Lock, LoaderCircle, RotateCcw } from 'lucide-react';
import { useI18n } from '../contexts/i18n-context';
import './PinSetupWizard.css';

const LENGTH = 6;
const keys = ['1', '2', '3', '4', '5', '6', '7', '8', '9', 'clear', '0', 'backspace'];

export function PinSetupWizard({ onSave, onCancel }: { onSave: (pin: string) => Promise<void>; onCancel?: () => void }) {
    const { t } = useI18n();
    const [first, setFirst] = useState('');
    const [digits, setDigits] = useState('');
    const [keypad, setKeypad] = useState(false);
    const [error, setError] = useState('');
    const [saving, setSaving] = useState(false);
    const input = useRef<HTMLInputElement>(null);
    const pending = useRef(false);
    const confirm = first.length === LENGTH;
    const complete = digits.length === LENGTH;
    const heading = confirm ? t('login.confirmPin') : t('login.setupPin');

    const edit = (value: string) => {
        if (pending.current) return;
        setError('');
        setDigits(value.replace(/\D/g, '').slice(0, LENGTH));
    };
    const back = () => {
        if (pending.current) return;
        setFirst('');
        edit('');
        input.current?.focus();
    };
    const proceed = async (event: React.FormEvent) => {
        event.preventDefault();
        if (pending.current || !complete) return;
        if (!confirm) {
            setFirst(digits);
            edit('');
            input.current?.focus();
            return;
        }
        if (digits !== first) {
            setDigits('');
            setError(t('login.pinMismatch'));
            input.current?.focus();
            return;
        }
        pending.current = true;
        setSaving(true);
        try {
            await onSave(first);
        } catch {
            pending.current = false;
            setSaving(false);
            setError(t('login.setupFailed'));
        }
    };
    return (
        <form className="pin-wizard" onSubmit={proceed} aria-labelledby="pin-title" aria-busy={saving}
            onKeyDown={e => { if (e.key === 'Escape' && confirm) back(); }}>
            <div className="pin-intro" key={confirm ? 'confirm' : 'new'} aria-live="polite">
                <Lock className="mx-auto h-8 w-8 text-yellow-600 dark:text-yellow-300" aria-hidden="true" />
                <h1 id="pin-title">{heading}</h1>
                <p id="pin-hint">{confirm ? t('login.confirmPinDesc') : t('login.setupPinDesc')}</p>
            </div>
            <div className="pin-slots" data-invalid={!!error}>
                <input ref={input} autoFocus type="password" autoComplete="new-password"
                    inputMode={keypad ? 'none' : 'numeric'} maxLength={LENGTH} disabled={saving}
                    aria-label={confirm ? t('login.confirmPin') : t('login.newPin')}
                    aria-describedby={error ? 'pin-hint pin-message' : 'pin-hint'} aria-invalid={!!error}
                    value={digits} onChange={e => edit(e.target.value)}
                    onClick={e => e.currentTarget.setSelectionRange(digits.length, digits.length)} />
                {Array.from({ length: LENGTH }, (_, i) => (
                    <span key={i} data-active={i === digits.length} aria-hidden="true">
                        {i < digits.length && <i />}
                    </span>
                ))}
            </div>
            {error && <p id="pin-message" role="alert">{error}</p>}
            {keypad && (
                <div className="pin-pad" id="setup-keypad">
                    {keys.map(key => (
                        <button type="button" key={key} disabled={saving}
                            aria-label={key === 'clear' ? t('login.clear') : key === 'backspace' ? t('login.backspace') : key}
                            onClick={() => {
                                edit(key === 'clear' ? '' : key === 'backspace' ? digits.slice(0, -1) : digits + key);
                                input.current?.focus();
                            }}>
                            {key === 'clear' ? <RotateCcw size={19} /> : key === 'backspace' ? <Delete size={21} /> : key}
                        </button>
                    ))}
                </div>
            )}
            <div className="pin-actions">
                {!confirm && onCancel && <button type="button" onClick={onCancel} disabled={saving}>{t('common.cancel')}</button>}
                {confirm && <button type="button" onClick={back} disabled={saving}>
                    <ArrowLeft size={18} />{t('common.back')}
                </button>}
                <button type="submit" className="whitespace-nowrap liquid-glass-modal-button pos-modal-primary" disabled={!complete || saving}>
                    {saving ? <><LoaderCircle className="motion-safe:animate-spin" size={19} />{t('common.saving')}</>
                        : confirm ? <>{t('login.savePin')}<Check size={19} /></>
                            : <>{t('common.continue')}<ArrowRight size={19} /></>}
                </button>
            </div>
            <button type="button" className="pin-keyboard-toggle" aria-expanded={keypad} disabled={saving}
                aria-controls={keypad ? 'setup-keypad' : undefined}
                onClick={() => { setKeypad(!keypad); input.current?.focus(); }}>
                <Keyboard size={20} />{t('login.pinKeyboard')}
            </button>
        </form>
    );
}
