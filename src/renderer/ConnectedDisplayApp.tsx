import { MotionConfig } from 'framer-motion';
import React, { lazy, Suspense } from 'react';
import { I18nextProvider } from 'react-i18next';
import i18n from '../lib/i18n';
import { ThemeProvider } from './contexts/theme-context';
import { ErrorBoundary } from './components/error/ErrorBoundary';
import type { ExternalDisplayKind } from './utils/externalDisplayKind';

const CustomerDisplay = lazy(() => import('./pages/CustomerDisplayPage'));
const KitchenDisplay = lazy(() => import('./pages/KitchenDisplayPage'));

// Neither the register nor its settings-synchronizing I18nProvider belongs
// here. Even the loading state must work without those contexts.
export function ConnectedDisplayApp({ kind }: { kind: ExternalDisplayKind }) {
  return (
    <MotionConfig reducedMotion="user">
      <I18nextProvider i18n={i18n}>
        <ErrorBoundary>
          <ThemeProvider>
            <Suspense fallback={<div role="status" className="h-screen bg-black" aria-busy="true" />}>
              {kind === 'kitchen_display' ? <KitchenDisplay /> : <CustomerDisplay />}
            </Suspense>
          </ThemeProvider>
        </ErrorBoundary>
      </I18nextProvider>
    </MotionConfig>
  );
}
