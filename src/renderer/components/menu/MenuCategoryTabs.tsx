import React, { useCallback, useEffect, useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { LayoutGroup } from 'framer-motion';
import { DashboardTabStrip } from '../OrderTabsBar';
import './menu-workspace.css';

type MenuFlavorType = 'savory' | 'sweet';

interface MenuCategoryFlavorItem {
  category_id?: string | null;
  categoryId?: string | null;
  category?: { id?: string | null } | string | null;
  flavor_type?: MenuFlavorType | 'all' | 'savoury' | null;
  flavorType?: MenuFlavorType | 'all' | 'savoury' | null;
}

interface MenuCategoryTabsProps {
  selectedCategory: string;
  onCategoryChange: (categoryId: string) => void;
  selectedSubcategory?: string;
  onSubcategoryChange?: (subcategoryId: string) => void;
  categories: Array<{ id: string; name: string; icon?: string }>;
  menuItems?: MenuCategoryFlavorItem[];
}

export const MenuCategoryTabs: React.FC<MenuCategoryTabsProps> = React.memo(({
  selectedCategory,
  onCategoryChange,
  selectedSubcategory = '',
  onSubcategoryChange,
  categories,
  menuItems = []
}) => {
  const { t } = useTranslation();
  const groupId = React.useId();

  const resolveItemCategoryId = (item: MenuCategoryFlavorItem): string | null => {
    if (typeof item.category_id === 'string' && item.category_id.trim()) return item.category_id;
    if (typeof item.categoryId === 'string' && item.categoryId.trim()) return item.categoryId;
    if (typeof item.category === 'string' && item.category.trim()) return item.category;
    if (item.category && typeof item.category === 'object' && typeof item.category.id === 'string' && item.category.id.trim()) {
      return item.category.id;
    }
    return null;
  };

  const normalizeFlavorType = (value: unknown): MenuFlavorType | null => {
    if (typeof value !== 'string') return null;
    const normalized = value.trim().toLowerCase();
    if (normalized === 'savoury') return 'savory';
    return normalized === 'savory' || normalized === 'sweet' ? normalized : null;
  };

  // Get subcategories that have actual items in the selected category.
  const getSubcategories = useCallback((categoryId: string) => {
    if (categoryId === 'all' || categoryId === 'featured') {
      return [];
    }

    const category = categories.find(cat => cat.id === categoryId);
    if (!category) return [];

    const categoryItems = menuItems.filter((item) => resolveItemCategoryId(item) === categoryId);
    const hasSavoryItems = categoryItems.some((item) => normalizeFlavorType(item.flavor_type ?? item.flavorType) === 'savory');
    const hasSweetItems = categoryItems.some((item) => normalizeFlavorType(item.flavor_type ?? item.flavorType) === 'sweet');

    return [
      ...(hasSavoryItems ? [{ id: `${categoryId}-savory`, name: t('menu.categories.savory', 'Savoury') }] : []),
      ...(hasSweetItems ? [{ id: `${categoryId}-sweet`, name: t('menu.categories.sweet') }] : [])
    ];
  }, [categories, menuItems, t]);

  const subcategories = useMemo(
    () => getSubcategories(selectedCategory),
    [getSubcategories, selectedCategory],
  );

  useEffect(() => {
    if (!onSubcategoryChange || !selectedSubcategory) return;

    const selectedSubcategoryStillExists = subcategories.some(
      (subcategory) => subcategory.id === selectedSubcategory,
    );
    if (!selectedSubcategoryStillExists) {
      onSubcategoryChange(subcategories[0]?.id ?? '');
    }
  }, [onSubcategoryChange, selectedSubcategory, subcategories]);

  const handleCategoryChange = useCallback((categoryId: string) => {
    onCategoryChange(categoryId);
    // Auto-select the first available flavor filter when this category has one.
    if (onSubcategoryChange) {
      const subs = getSubcategories(categoryId);
      onSubcategoryChange(subs.length > 0 ? subs[0].id : '');
    }
  }, [onCategoryChange, onSubcategoryChange, getSubcategories]);

  return (
    <div className="menu-filters shrink-0">
      <div data-testid="menu-categories">
        <LayoutGroup id={groupId}>
          <DashboardTabStrip
            scrollRow
            tabs={categories.map(({ id, name }) => ({ id, label: name }))}
            activeTab={selectedCategory}
            onTabChange={handleCategoryChange}
            label={t('menu.allCategories')}
          />
        </LayoutGroup>
      </div>
      {subcategories.length > 0 && (
        <div data-testid="menu-subcategories" className="menu-flavors">
          <LayoutGroup id={groupId + '-flavor'}>
            <DashboardTabStrip
              scrollRow
              tabs={subcategories.map(({ id, name }) => ({ id, label: name }))}
              activeTab={selectedSubcategory}
              onTabChange={id => onSubcategoryChange?.(id)}
              label={categories.find(category => category.id === selectedCategory)?.name || t('menu.allCategories')}
            />
          </LayoutGroup>
        </div>
      )}
    </div>
  );
});
