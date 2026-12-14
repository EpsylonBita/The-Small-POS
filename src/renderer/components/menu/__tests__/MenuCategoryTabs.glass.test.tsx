import React, { useState } from 'react';
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { MenuCategoryTabs } from '../MenuCategoryTabs';

vi.mock('react-i18next', async () => {
  const { useTranslationEn } = await import('../../../test/en-translate');
  return { useTranslation: useTranslationEn };
});

afterEach(cleanup);

function MenuFilters({ start = 'featured' }: { start?: string }) {
  const [category, setCategory] = useState(start);
  const [flavor, setFlavor] = useState('');
  return <MenuCategoryTabs
    categories={[{ id: 'featured', name: 'Featured' }, { id: 'breakfast', name: 'Breakfast' }]}
    menuItems={[{ category_id: 'breakfast', flavor_type: 'savory' }, { category_id: 'breakfast', flavor_type: 'sweet' }]}
    selectedCategory={category}
    selectedSubcategory={flavor}
    onCategoryChange={setCategory}
    onSubcategoryChange={setFlavor}
  />;
}

describe('Menu category and flavor strips', () => {
  it('moves through categories and flavors independently and clears hidden filters', () => {
    render(<MenuFilters />);
    const categories = within(screen.getByTestId('menu-categories'));
    fireEvent.keyDown(categories.getByRole('tab', { selected: true }), { key: 'ArrowRight' });
    expect(categories.getByRole('tab', { selected: true })).toHaveTextContent('Breakfast');
    const flavors = within(screen.getByTestId('menu-subcategories'));
    expect(flavors.getByRole('tab', { selected: true })).toHaveTextContent('Savoury');
    fireEvent.click(flavors.getByRole('tab', { name: 'Sweet' }));
    expect(flavors.getByRole('tab', { selected: true })).toHaveTextContent('Sweet');
    expect(categories.getByRole('tab', { selected: true })).toHaveTextContent('Breakfast');
    fireEvent.click(categories.getByRole('tab', { name: 'Featured' }));
    expect(screen.queryByTestId('menu-subcategories')).toBeNull();
  });

  it('leaves all flavors unselected when a shortcut opens the whole category', () => {
    render(<MenuFilters start="breakfast" />);
    const flavors = within(screen.getByTestId('menu-subcategories'));
    expect(flavors.queryByRole('tab', { selected: true })).toBeNull();
    const first = flavors.getAllByRole('tab')[0];
    expect(first.tabIndex).toBe(0);
    fireEvent.keyDown(first, { key: 'End' });
    expect(flavors.getByRole('tab', { selected: true })).toHaveFocus();
  });
});
