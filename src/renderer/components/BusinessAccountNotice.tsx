import React from 'react';
import { useTranslation } from 'react-i18next';
import { create } from 'zustand';

const useBusinessAccount = create<'closed' | 'inactive' | null>(() => null);

export function updateBusinessAccount(value: unknown) {
  if (value === null || value === 'closed' || value === 'inactive') useBusinessAccount.setState(value);
}

export function BusinessAccountNotice() {
  const { t } = useTranslation();
  const account = useBusinessAccount();
  if (!account) return null;
  return <p role="status" className="text-sm break-words">
    {account === 'closed' ? t('settings.businessAccountClosed') : t('settings.businessAccountInactive')}
  </p>;
}
