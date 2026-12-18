import React from 'react';
import { Moon, Sun, SunMoon } from 'lucide-react';
import { toast } from 'react-hot-toast';
import { useTheme } from '../contexts/theme-context';
import { useI18n } from '../contexts/i18n-context';
import './ThemeToggle.css';

export default function ThemeToggle() {
    const { theme, setTheme } = useTheme();
    const { t } = useI18n();
    const cycle = (event: React.MouseEvent<HTMLButtonElement>) => {
        try {
            setTheme(theme === 'auto' ? 'dark' : theme === 'dark' ? 'light' : 'auto', event.currentTarget);
        } catch {
            toast.error(t('errors.saveFailed'));
        }
    };
    const Icon = theme === 'auto' ? SunMoon : theme === 'dark' ? Moon : Sun;
    return (
        <button type="button" onClick={cycle} className="pos-theme-orb" data-mode={theme}
            aria-label={t('app.themeToggle.title', { theme: t(`theme.${theme}`) })}>
            <Icon key={theme} size={25} strokeWidth={1.85} aria-hidden="true" />
        </button>
    );
}
