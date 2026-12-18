import { useTranslation } from 'react-i18next';

export const dispatchNoticeButton = 'min-h-touch rounded-lg border border-(--pos-s-border) px-4 py-2 active:scale-[0.98] focus-visible:ring-2 focus-visible:ring-yellow-400';
export const dispatchNoticePanel = 'pointer-events-auto w-[min(30rem,calc(100vw-2rem))] rounded-2xl border border-(--pos-s-border) bg-(--pos-s-surface) p-4 text-sm text-(--pos-s-fg) shadow-xl';

export function DriverAcceptanceToast({ driver, number, onChangeDriver, onDismiss }: {
  driver: string;
  number: string;
  onChangeDriver: () => void;
  onDismiss: () => void;
}) {
  const { t } = useTranslation();
  return (
    <div role="status" aria-live="polite" className={dispatchNoticePanel}>
      <p>{t('driverAcceptance.notice', { driver, number })}</p>
      <div className="mt-3 flex flex-wrap gap-2">
        <button type="button" className={dispatchNoticeButton} onClick={onChangeDriver}>{t('driverAcceptance.changeDriver')}</button>
        <button type="button" className={dispatchNoticeButton} onClick={onDismiss}>{t('driverAcceptance.dismiss')}</button>
      </div>
    </div>
  );
}
