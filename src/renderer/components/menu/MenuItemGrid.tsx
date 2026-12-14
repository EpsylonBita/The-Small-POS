import React, { useEffect, useMemo, useState } from 'react';
import { createPortal } from 'react-dom';
import { useCashierPortalProps } from '../../contexts/cashier-gate-context';
import { useTranslation } from 'react-i18next';
import { useTheme } from '../../contexts/theme-context';
import { MenuItemCard } from './MenuItemCard';
import { ComboCard } from './ComboCard';
import type { MenuItem } from '../../services/MenuService';
import { AlertTriangle, Layers, LayoutGrid, Utensils } from 'lucide-react';
import type { MenuCombo } from '@shared/types/combo';
import { resolveMenuItemPrice } from '../../utils/order-type-pricing';
import { getPosMenuImageUrl } from '../../utils/menuImages';
import {
  buildFeaturedMenuNavigationShortcuts,
  rankFeaturedMenuItems,
  type FeaturedMenuCategoryLike,
  type FeaturedSellerRanking,
} from '../../utils/featured-menu-items';

interface MenuItemGridProps {
  menuItems: MenuItem[];
  loading?: boolean;
  error?: string | null;
  selectedCategory: string;
  selectedSubcategory?: string;
  onItemSelect: (item: MenuItem) => void;
  orderType?: 'pickup' | 'delivery' | 'dine-in';
  onSyncMenu?: () => void;
  onQuickAdd?: (item: MenuItem, quantity: number) => void;
  searchQuery?: string;
  // Top seller IDs for featured category filtering
  topSellerIds?: Set<string>;
  featuredRankedIds?: string[];
  topSellers?: FeaturedSellerRanking[];
  categories?: FeaturedMenuCategoryLike[];
  onShortcutNavigate?: (categoryId: string, subcategoryId?: string) => void;
  // Combo mode
  comboMode?: boolean;
  combos?: MenuCombo[];
  onComboSelect?: (combo: MenuCombo) => void;
}

interface MenuItemPreviewState {
  id: string;
  ingredients: string;
  center: number;
  top: number;
}

export const MenuItemGrid: React.FC<MenuItemGridProps> = ({
  menuItems,
  loading = false,
  error = null,
  selectedCategory,
  selectedSubcategory = '',
  onItemSelect,
  orderType = 'pickup',
  onSyncMenu,
  onQuickAdd,
  searchQuery = '',
  topSellerIds,
  featuredRankedIds = [],
  topSellers = [],
  categories,
  onShortcutNavigate,
  comboMode = false,
  combos = [],
  onComboSelect,
}) => {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const [preview, setPreview] = useState<MenuItemPreviewState | null>(null);
  const cashierPortalProps = useCashierPortalProps();
  const normalizedSearchQuery = searchQuery.trim().toLocaleLowerCase();

  const previewId = React.useId();
  const showIngredients = (item: MenuItem, card: HTMLElement) => {
    // Some catalogs supply the recipe as a single description instead of individual names.
    const recipe = item.ingredientDisplayNames ?? item.ingredients;
    const names = Array.isArray(recipe)
      ? recipe.flatMap(name => typeof name === 'string' && name.trim() ? [name.trim()] : [])
      : [];
    const ingredients = names.join(', ') || item.description?.trim();
    if (!ingredients) return;

    const bounds = card.getBoundingClientRect();
    const viewportTop = card.closest('.menu-catalog')?.getBoundingClientRect().top ?? 0;
    setPreview({
      id: item.id,
      ingredients,
      center: bounds.left + bounds.width / 2,
      top: Math.max(bounds.top, viewportTop),
    });
  };

  useEffect(() => {
    if (!preview || cashierPortalProps.inert) return;
    const dismiss = () => setPreview(null);
    const onKeyDown = (event: KeyboardEvent) => {
      // Escape belongs to the bubble before the containing order dialog.
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        dismiss();
      } else if (event.key === 'Tab') {
        dismiss();
      }
    };
    const onScroll = (event: Event) => {
      if (event.target instanceof Element && event.target.closest('[role="tooltip"]')) return;
      dismiss();
    };
    window.addEventListener('keydown', onKeyDown, true);
    window.addEventListener('resize', dismiss);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      window.removeEventListener('keydown', onKeyDown, true);
      window.removeEventListener('resize', dismiss);
      window.removeEventListener('scroll', onScroll, true);
    };
  }, [preview, cashierPortalProps.inert]);

  const featuredMenuItems = useMemo(() => {
    const ranking = topSellers.length > 0
      ? topSellers
      : (featuredRankedIds.length > 0
          ? featuredRankedIds
          : Array.from(topSellerIds ?? []))
        .map((menuItemId) => ({
          menuItemId,
          name: '',
          categoryId: null,
        }));

    return rankFeaturedMenuItems(menuItems, ranking);
  }, [featuredRankedIds, menuItems, topSellerIds, topSellers]);

  const featuredNavigationShortcuts = useMemo(
    () => buildFeaturedMenuNavigationShortcuts(featuredMenuItems, categories ?? []),
    [categories, featuredMenuItems],
  );

  const visibleMenuItems = useMemo(() => {
    let items: MenuItem[];

    if (normalizedSearchQuery) {
      const activeCategoryIds = categories && new Set(categories.map((category) => category.id));
      items = menuItems.filter((item) =>
        item.is_available !== false && item.is_active !== false &&
        (!activeCategoryIds || !item.category_id || activeCategoryIds.has(item.category_id))
      );
    } else if (selectedCategory === 'all') {
      items = menuItems;
    } else if (selectedCategory === 'featured') {
      items = featuredMenuItems;
    } else {
      items = menuItems.filter((item) => item.category_id === selectedCategory);
    }

    if (!normalizedSearchQuery && selectedSubcategory) {
      const isSavory = selectedSubcategory.includes('savory');
      const isSweet = selectedSubcategory.includes('sweet');

      if (isSavory || isSweet) {
        const targetFlavorType = isSweet ? 'sweet' : 'savory';
        items = items.filter((item) => item.flavor_type === targetFlavorType);
      } else {
        const isCustomizable = selectedSubcategory.includes('customizable');
        items = items.filter((item) => Boolean(item.is_customizable) === isCustomizable);
      }
    }

    const seenItemIds = new Set<string>();
    const uniqueItems: MenuItem[] = [];
    for (const item of items) {
      const isValid = Boolean(item.id && item.name && item.price !== undefined);
      if (!isValid) {
        console.warn('Invalid menu item detected:', item);
        continue;
      }
      if (seenItemIds.has(item.id)) continue;
      seenItemIds.add(item.id);
      uniqueItems.push(item);
    }

    if (!normalizedSearchQuery) return uniqueItems;

    return uniqueItems.filter((item) =>
      item.name?.toLocaleLowerCase().includes(normalizedSearchQuery)
    );
  }, [
    categories,
    featuredMenuItems,
    menuItems,
    normalizedSearchQuery,
    selectedCategory,
    selectedSubcategory,
  ]);

  // Combo mode - render combo cards instead of menu items
  if (comboMode && onComboSelect && !normalizedSearchQuery) {
    if (combos.length === 0) {
      return (
        <div className="flex-1 p-4 overflow-y-auto scrollbar-hide flex items-center justify-center">
          <div className="text-center">
            <Utensils className={`w-12 h-12 mb-4 mx-auto ${
              resolvedTheme === 'dark' ? 'text-gray-600' : 'text-gray-400'
            }`} />
            <p className={`text-lg font-medium mb-2 ${
              resolvedTheme === 'dark' ? 'text-gray-300' : 'text-gray-600'
            }`}>
              {t('menu.combos.noCombos', 'No combos available')}
            </p>
          </div>
        </div>
      );
    }

    return (
      <div className="menu-catalog flex-1 min-h-0 overflow-y-auto touch-scroll scrollbar-hide">
        <div className="menu-product-grid grid gap-2.5 sm:gap-3">
          {combos.map((combo) => (
            <ComboCard
              key={combo.id}
              combo={combo}
              orderType={orderType}
              onSelect={onComboSelect}
            />
          ))}
        </div>
      </div>
    );
  }

  if (loading) {
    return (
      <div className="menu-catalog flex-1 min-h-0 overflow-y-auto scrollbar-hide">
        <div className="menu-product-grid grid gap-2.5 sm:gap-3">
          {[1, 2, 3, 4, 5, 6, 7, 8].map(i => (
            <div
              key={i}
              className={`aspect-square rounded-xl animate-pulse ${
                resolvedTheme === 'dark' ? 'bg-gray-700/30' : 'bg-gray-200/50'
              }`}
            />
          ))}
        </div>
      </div>
    );
  }

  if (error) {
    return (
      <div className="flex-1 p-4 overflow-y-auto scrollbar-hide flex items-center justify-center">
        <div className="text-center">
          <AlertTriangle className={`w-12 h-12 mb-4 mx-auto ${
            resolvedTheme === 'dark' ? 'text-gray-600' : 'text-gray-400'
          }`} />
          <p className={`text-lg font-medium mb-2 ${
            resolvedTheme === 'dark' ? 'text-gray-300' : 'text-gray-600'
          }`}>
            {error}
          </p>
          <p className={`text-sm mb-4 ${
            resolvedTheme === 'dark' ? 'text-gray-400' : 'text-gray-500'
          }`}>
            {t('menu.grid.errorDescription')}
          </p>
          {onSyncMenu && (
            <button
              onClick={onSyncMenu}
              className={`px-4 py-2 rounded-lg font-medium transition-colors ${
                resolvedTheme === 'dark'
                  ? 'bg-yellow-400 text-black active:bg-yellow-500'
                  : 'bg-yellow-400 text-black active:bg-yellow-500'
              }`}
            >
              {t('menu.grid.syncMenuData')}
            </button>
          )}
        </div>
      </div>
    );
  }

  if (visibleMenuItems.length === 0) {
    return (
      <div className="flex-1 p-4 overflow-y-auto scrollbar-hide flex items-center justify-center">
        <div className="text-center">
          <Utensils className={`w-12 h-12 mb-4 mx-auto ${
            resolvedTheme === 'dark' ? 'text-gray-600' : 'text-gray-400'
          }`} />
          <p className={`text-lg font-medium mb-2 ${
            resolvedTheme === 'dark' ? 'text-gray-300' : 'text-gray-600'
          }`}>
            {t('menu.grid.noItems')}
          </p>
          {!normalizedSearchQuery && (
            <p className={`text-sm mb-4 ${
              resolvedTheme === 'dark' ? 'text-gray-400' : 'text-gray-500'
            }`}>
              {t('menu.grid.noItemsDescription')}
            </p>
          )}
          {onSyncMenu && (
            <button
              onClick={onSyncMenu}
              className={`px-4 py-2 rounded-lg font-medium transition-colors ${
                resolvedTheme === 'dark'
                  ? 'bg-yellow-400 text-black active:bg-yellow-500'
                  : 'bg-yellow-400 text-black active:bg-yellow-500'
              }`}
            >
              {t('menu.grid.syncMenuData')}
            </button>
          )}
        </div>
      </div>
    );
  }

  return (
    <div className="menu-catalog flex-1 min-h-0 overflow-y-auto touch-scroll scrollbar-hide">
      {preview && !cashierPortalProps.inert && createPortal(
        <div {...cashierPortalProps} className="fixed inset-0 z-2147483001" onPointerDown={() => setPreview(null)}>
          <div
            role="tooltip"
            id={previewId}
            className="menu-ingredient-bubble"
            style={{
              left: preview.center,
              bottom: `calc(100% - ${preview.top}px + 11px)`,
              maxWidth: Math.min(328, 2 * (Math.min(preview.center, window.innerWidth - preview.center) - 10)),
            }}
            onPointerDown={event => event.stopPropagation()}
          >
            <div className="overflow-y-auto scrollbar-hide" style={{ maxHeight: Math.max(44, preview.top - 24) }}>
              {preview.ingredients}
            </div>
          </div>
        </div>,
        document.body,
      )}
      {selectedCategory === 'featured'
        && !normalizedSearchQuery
        && onShortcutNavigate
        && featuredNavigationShortcuts.length > 0 && (
          <section
            className="menu-shortcuts"
            aria-label={t('menu.featuredShortcuts.quickAccess')}
            data-testid="featured-menu-shortcuts"
          >
            <div className="flex items-baseline justify-between gap-3">
              <h3 className="menu-section-label">
                {t('menu.featuredShortcuts.quickAccess')}
              </h3>
              <span className="hidden text-xs text-(--pos-s-muted) lg:inline">
                {t('menu.featuredShortcuts.hint')}
              </span>
            </div>
            <div className="pos-scroll-row gap-2">
              {featuredNavigationShortcuts.map((shortcut) => {
                const flavorName = shortcut.flavorType
                  ? t(`menu.categories.${shortcut.flavorType}`)
                  : '';
                const label = shortcut.kind === 'category'
                  ? shortcut.categoryName
                  : `${shortcut.categoryName} · ${flavorName}`;

                return (
                  <button
                    key={shortcut.id}
                    type="button"
                    onClick={() => onShortcutNavigate(shortcut.categoryId, shortcut.subcategoryId)}
                    className="menu-shortcut flex min-h-11 shrink-0 items-center gap-2 whitespace-nowrap px-3 text-sm font-semibold"
                    aria-label={
                      shortcut.kind === 'category'
                        ? t('menu.featuredShortcuts.openCategory', { category: shortcut.categoryName })
                        : t('menu.featuredShortcuts.openSubcategory', {
                            category: shortcut.categoryName,
                            subcategory: flavorName,
                          })
                    }
                  >
                    {shortcut.kind === 'category'
                      ? <LayoutGrid size={16} aria-hidden="true" />
                      : <Layers size={16} aria-hidden="true" />}
                    <span>{label}</span>
                  </button>
                );
              })}
            </div>
          </section>
        )}
      {selectedCategory === 'featured' && !normalizedSearchQuery && (
        <h3
          className="menu-section-label mb-2"
          data-testid="featured-menu-items-heading"
        >
          {t('menu.featuredShortcuts.frequentItems')}
        </h3>
      )}
      <div className="menu-product-grid grid gap-2.5 sm:gap-3">
        {visibleMenuItems.map((item) => {
          // Tier-price resolution lives in a shared util so cart-repricing
          // in MenuModal (when order type changes mid-edit) uses exactly
          // the same fallback chain as the grid displays here.
          const displayPrice = resolveMenuItemPrice(item, orderType);

          return (
            <MenuItemCard
              key={item.id}
              item={{
                id: item.id,
                name: item.name || '',
                description: item.description || '',
                price: displayPrice,
                category: item.category_id,
                preparationTime: item.preparation_time || item.preparationTime || 0,
                image: getPosMenuImageUrl(item) || '',
                is_customizable: item.is_customizable,
                ingredients: item.ingredients || null,
                customizations: item.customizations,
              }}
              orderType={orderType}
              onSelect={() => onItemSelect(item)}
              onQuickAdd={onQuickAdd ? (_cardItem, quantity) => onQuickAdd(item, quantity) : undefined}
              previewId={preview?.id === item.id ? previewId : undefined}
              onPreview={card => showIngredients(item, card)}
            />
          );
        })}
      </div>
    </div>
  );
};
