import React from 'react';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import MenuManagementPage from '../MenuManagementPage';

vi.mock('../../../lib', () => ({
  getBridge: () => ({
    menu: {
      getCategories: async () => [{ id: 'c', name_en: 'Coffee', name_el: 'Καφές' }],
      getSubcategories: async () => [{ id: 'm', name: 'Espresso', base_price: 2, is_available: true }],
      getIngredients: async () => [{ id: 'i', name: 'Milk', is_available: true }],
    },
    branchData: { getCatalogOffers: async () => ({ success: true, data: { offers: [] } }) },
  }),
  onEvent: vi.fn(),
  offEvent: vi.fn(),
}));

vi.mock('../../hooks/usePlatformItemAvailability', () => ({
  usePlatformItemAvailability: () => ({ statusesFor: () => [], refresh: vi.fn() }),
}));

vi.mock('react-i18next', async importOriginal => ({
  ...await importOriginal<typeof import('react-i18next')>(),
  useTranslation: () => ({
    t: (key: string, fallback?: string) => fallback || key,
    i18n: { language: 'en' },
  }),
}));

afterEach(cleanup);

describe('Menu Management search', () => {
  it.each([
    ['Categories', 'Coffee'],
    ['Menu Items', 'Espresso'],
    ['Ingredients', 'Milk'],
  ])('clears %s with Escape and preserves focus', async (tab, item) => {
    const parent = vi.fn();
    render(<div onKeyDown={parent}><MenuManagementPage /></div>);
    await screen.findByText('Coffee');
    fireEvent.click(screen.getByRole('button', { name: tab }));
    await screen.findByText(item);
    const input = screen.getByRole('textbox');
    input.focus();
    fireEvent.change(input, { target: { value: 'missing' } });
    expect(screen.queryByText(item)).not.toBeInTheDocument();
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(screen.getByText(item)).toBeInTheDocument();
    expect(input).toHaveValue('');
    expect(input).toHaveFocus();
    expect(parent).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(parent).toHaveBeenCalledTimes(1);
  });

  it('preserves composition and leaves other keys to the existing handlers', async () => {
    const parent = vi.fn();
    render(<div onKeyDown={parent}><MenuManagementPage /></div>);
    await screen.findByText('Coffee');
    const input = screen.getByRole('textbox');
    fireEvent.change(input, { target: { value: 'Cof' } });
    fireEvent.keyDown(input, { key: 'Escape', isComposing: true });
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(input).toHaveValue('Cof');
    expect(parent).toHaveBeenCalledTimes(2);
  });

  it('returns focus from the existing offers clear action', async () => {
    render(<MenuManagementPage />);
    await screen.findByText('Coffee');
    fireEvent.click(screen.getByRole('button', { name: 'Offers' }));
    await screen.findByText('No offers configured');
    const input = screen.getByRole('textbox');
    fireEvent.change(input, { target: { value: 'missing' } });
    const clear = screen.getByRole('button', { name: 'Clear search' });
    clear.focus();
    fireEvent.click(clear);
    expect(input).toHaveValue('');
    expect(input).toHaveFocus();
    expect(screen.getByText('No offers configured')).toBeInTheDocument();
  });
});
