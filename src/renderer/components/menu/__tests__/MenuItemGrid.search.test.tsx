import React from 'react';
import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { MenuItemGrid } from '../MenuItemGrid';
import type { MenuItem } from '../../../services/MenuService';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }), initReactI18next: { type: '3rdParty', init: () => {} } }));
vi.mock('../../../../lib/i18n', () => ({ default: { language: 'en' } }));
vi.mock('../../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'light' }) }));
vi.mock('../../../utils/format', () => ({ formatCurrency: (value: number) => String(value) }));

afterEach(cleanup);

const coffee: MenuItem = { id: 'coffee', category_id: 'drinks', name: 'Coffee', price: 3, flavor_type: 'sweet' };
const moussaka: MenuItem = { id: 'moussaka', category_id: 'mains', name: 'Moussaka', price: 12, flavor_type: 'savory' };
const props = {
  categories: [{ id: 'drinks', name: 'Drinks' }, { id: 'mains', name: 'Mains' }],
  menuItems: [coffee, moussaka],
  onItemSelect: vi.fn(),
};

describe('Windows ordering menu search', () => {
  it('finds an available main while Drinks and Sweet are selected', () => {
    const menuItems = [
      ...props.menuItems,
      { ...moussaka, id: 'sold-out', name: 'Sold-out Moussaka', is_available: false },
      { ...moussaka, id: 'hidden', name: 'Hidden Moussaka', category_id: 'hidden' },
      moussaka,
    ];
    const gridProps = { ...props, menuItems, selectedCategory: 'drinks', selectedSubcategory: 'drinks-sweet' };
    const view = render(<MenuItemGrid {...gridProps} />);
    expect(screen.getByText('Coffee')).toBeTruthy();
    expect(screen.queryByText('Moussaka')).toBeNull();

    view.rerender(<MenuItemGrid {...gridProps} searchQuery="  moussaka  " />);
    expect(screen.getByText('Moussaka')).toBeTruthy();
    expect(screen.queryByText('Sold-out Moussaka')).toBeNull();
    expect(screen.queryByText('Hidden Moussaka')).toBeNull();
    expect(screen.queryByText('Coffee')).toBeNull();

    view.rerender(<MenuItemGrid {...gridProps} searchQuery="Baklava" />);
    expect(screen.getByText('menu.grid.noItems')).toBeTruthy();
    expect(screen.queryByText('menu.grid.noItemsDescription')).toBeNull();
  });

  it('finds an item outside the ten ranked Featured items', () => {
    const rankedItems = Array.from({ length: 10 }, (_, i) => ({
      ...coffee, id: `drink-${i}`, name: `Drink ${i}`,
    }));
    const gridProps = {
      ...props,
      menuItems: [...rankedItems, moussaka],
      selectedCategory: 'featured',
      featuredRankedIds: rankedItems.map(item => item.id),
    };
    const view = render(<MenuItemGrid {...gridProps} />);
    expect(screen.getByText('Drink 0')).toBeTruthy();
    expect(screen.queryByText('Moussaka')).toBeNull();

    view.rerender(<MenuItemGrid {...gridProps} searchQuery="Moussaka" />);
    expect(screen.getByText('Moussaka')).toBeTruthy();
  });

  it('returns to the selected category when the query is blank', () => {
    const gridProps = { ...props, selectedCategory: 'mains' };
    const view = render(<MenuItemGrid {...gridProps} searchQuery="Coffee" />);
    expect(screen.getByText('Coffee')).toBeTruthy();

    view.rerender(<MenuItemGrid {...gridProps} searchQuery="   " />);
    expect(screen.getByText('Moussaka')).toBeTruthy();
    expect(screen.queryByText('Coffee')).toBeNull();
    view.rerender(<MenuItemGrid {...gridProps} />);
    expect(screen.getByText('Moussaka')).toBeTruthy();
    expect(screen.queryByText('Coffee')).toBeNull();
  });
});
