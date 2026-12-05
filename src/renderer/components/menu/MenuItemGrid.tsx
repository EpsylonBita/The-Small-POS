import React, { useEffect, useMemo, useState } from 'react';
import { createPortal } from 'react-dom';
import { useCashierPortalProps } from '../../contexts/cashier-gate-context';
import { useTranslation } from 'react-i18next';
import { useTheme } from '../../contexts/theme-context';
import { MenuItemCard } from './MenuItemCard';
import { ComboCard } from './ComboCard';
import type { MenuItem } from '../../services/MenuService';
import { AlertTriangle, Layers, LayoutGrid, Utensils, X } from 'lucide-react';
import { formatCurrency } from '../../utils/format';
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

interface MenuItemPreview {
  id: string;
  name: string;
  description: string;
  price: number;
  category: string;
  preparationTime: number;
  image?: string;
  is_customizable?: boolean;
  ingredients?: string[] | null;
  customizations?: MenuItem['customizations'];
}

interface MenuItemPreviewState {
  item: MenuItemPreview;
  anchorRect: DOMRect;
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

  const previewPosition = useMemo(() => {
    if (!preview) return null;

    const width = Math.min(360, Math.max(280, window.innerWidth - 32));
    const heightEstimate = 280;
    const gap = 12;
    const centeredLeft = preview.anchorRect.left + (preview.anchorRect.width / 2) - (width / 2);
    const left = Math.min(Math.max(16, centeredLeft), Math.max(16, window.innerWidth - width - 16));
    const preferredTop = preview.anchorRect.top - heightEstimate - gap;
    const fallbackTop = preview.anchorRect.bottom + gap;
    const top = preferredTop >= 16
      ? preferredTop
      : Math.min(Math.max(16, fallbackTop), Math.max(16, window.innerHeight - heightEstimate - 16));

    return { left, top, width };
  }, [preview]);

  useEffect(() => {
    if (!preview || cashierPortalProps.inert) return;

    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setPreview(null);
      }
    };
    const closeOnViewportChange = () => setPreview(null);

    window.addEventListener('keydown', closeOnEscape);
    window.addEventListener('resize', closeOnViewportChange);
    window.addEventListener('scroll', closeOnViewportChange, true);

    return () => {
      window.removeEventListener('keydown', closeOnEscape);
      window.removeEventListener('resize', closeOnViewportChange);
      window.removeEventListener('scroll', closeOnViewportChange, true);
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
      <div className="flex-1 p-2 sm:p-3 overflow-y-auto touch-scroll scrollbar-hide">
        <div className="grid grid-cols-2 sm:grid-cols-3 md:grid-cols-3 lg:grid-cols-4 xl:grid-cols-5 2xl:grid-cols-6 gap-2.5 sm:gap-3">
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
      <div className="flex-1 p-2 sm:p-3 overflow-y-auto scrollbar-hide">
        <div className="grid grid-cols-2 sm:grid-cols-3 md:grid-cols-3 lg:grid-cols-4 xl:grid-cols-5 2xl:grid-cols-6 gap-2.5 sm:gap-3">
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
    <div className="flex-1 p-2 sm:p-3 overflow-y-auto touch-scroll scrollbar-hide">
      {preview && previewPosition && createPortal(
        <div {...cashierPortalProps} className="fixed inset-0 z-2147483001" onPointerDown={() => setPreview(null)}>
          <div
            className={`absolute max-h-[min(70vh,22rem)] overflow-hidden rounded-2xl border p-4 shadow-2xl backdrop-blur-2xl ${
              resolvedTheme === 'dark'
                ? 'border-white/15 bg-zinc-950/85 text-white shadow-black/50'
                : 'border-white/70 bg-white/90 text-gray-950 shadow-gray-900/20'
            }`}
            style={{
              left: previewPosition.left,
              top: previewPosition.top,
              width: previewPosition.width,
            }}
            onPointerDown={(event) => event.stopPropagation()}
            role="dialog"
            aria-modal="false"
            aria-label={preview.item.name}
          >
            <div className="mb-3 flex items-start justify-between gap-3">
              <div className="min-w-0">
                <h4 className="line-clamp-2 text-xl font-bold leading-tight">
                  {preview.item.name}
                </h4>
                <span className={`mt-1 block text-lg font-bold ${
                  resolvedTheme === 'dark' ? 'text-emerald-400' : 'text-emerald-600'
                }`}>
                  {preview.item.is_customizable ? t('menu.item.from') : ''}{formatCurrency(preview.item.price)}
                </span>
              </div>
              <button
                type="button"
                onClick={() => setPreview(null)}
                className="liquid-glass-modal-close shrink-0"
                aria-label={t('common.actions.close')}
              >
                <X className="h-5 w-5" aria-hidden="true" />
              </button>
            </div>

            <div className="max-h-56 overflow-y-auto pr-1 scrollbar-hide">
              {preview.item.description ? (
                <p className={`text-base font-semibold leading-relaxed ${
                  'text-(--pos-s-muted)'
                }`}>
                  {preview.item.description}
                </p>
              ) : (
                <p className={resolvedTheme === 'dark' ? 'text-zinc-400' : 'text-gray-500'}>
                  {t('menu.item.noDescription', 'No description available')}
                </p>
              )}

              {(preview.item.ingredients?.filter(Boolean).length ?? 0) > 0 && (
                <div className="mt-4">
                  <div className={`mb-2 text-xs font-semibold uppercase tracking-wide ${
                    resolvedTheme === 'dark' ? 'text-zinc-400' : 'text-gray-500'
                  }`}>
                    {t('menu.cart.ingredients')}
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    {preview.item.ingredients!.filter(Boolean).map((ingredient, index) => (
                      <span
                        key={`${preview.item.id}-glance-ingredient-${index}`}
                        className={`rounded-full px-2.5 py-1 text-xs font-semibold ${
                          resolvedTheme === 'dark'
                            ? 'bg-(--pos-s-surface-2) text-yellow-800 dark:text-yellow-200'
                            : 'bg-(--pos-s-surface-2) text-yellow-800'
                        }`}
                      >
                        {ingredient}
                      </span>
                    ))}
                  </div>
                </div>
              )}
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
            className={`mb-3 rounded-2xl border p-3 shadow-xs backdrop-blur-md ${
              resolvedTheme === 'dark'
                ? 'border-white/10 bg-white/4 shadow-black/20'
                : 'border-white/80 bg-white/65 shadow-gray-900/5'
            }`}
            aria-label={t('menu.featuredShortcuts.quickAccess')}
            data-testid="featured-menu-shortcuts"
          >
            <div className="mb-2 flex items-baseline justify-between gap-3 px-0.5">
              <h3 className={`text-sm font-bold ${
                resolvedTheme === 'dark' ? 'text-zinc-100' : 'text-gray-900'
              }`}>
                {t('menu.featuredShortcuts.quickAccess')}
              </h3>
              <span className={`text-xs ${
                resolvedTheme === 'dark' ? 'text-zinc-400' : 'text-gray-500'
              }`}>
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
                    className={`flex min-h-[42px] shrink-0 items-center gap-2 whitespace-nowrap rounded-xl border px-3 py-2 text-[13px] font-semibold antialiased shadow-xs transition-all duration-150 active:scale-[0.98] ${
                      resolvedTheme === 'dark'
                        ? 'border-white/12 bg-white/8 text-zinc-100 shadow-black/20 active:border-(--pos-s-border) active:bg-yellow-400 active:text-black'
                        : 'border-white/80 bg-white/90 text-gray-800 shadow-gray-900/5 active:border-yellow-500 active:bg-yellow-400 active:text-black'
                    }`}
                    aria-label={
                      shortcut.kind === 'category'
                        ? t('menu.featuredShortcuts.openCategory', { category: shortcut.categoryName })
                        : t('menu.featuredShortcuts.openSubcategory', {
                            category: shortcut.categoryName,
                            subcategory: flavorName,
                          })
                    }
                  >
                    {shortcut.kind === 'category' ? (
                      <LayoutGrid
                        aria-hidden="true"
                        className={`h-4 w-4 shrink-0 ${
                          resolvedTheme === 'dark' ? 'text-yellow-300' : 'text-(--pos-s-fg)'
                        }`}
                      />
                    ) : (
                      <Layers
                        aria-hidden="true"
                        className={`h-4 w-4 shrink-0 ${
                          resolvedTheme === 'dark' ? 'text-yellow-300' : 'text-(--pos-s-fg)'
                        }`}
                      />
                    )}
                    <span>{label}</span>
                  </button>
                );
              })}
            </div>
          </section>
        )}
      {selectedCategory === 'featured' && !normalizedSearchQuery && (
        <h3
          className={`mb-2 px-0.5 text-sm font-bold ${
            resolvedTheme === 'dark' ? 'text-zinc-200' : 'text-gray-800'
          }`}
          data-testid="featured-menu-items-heading"
        >
          {t('menu.featuredShortcuts.frequentItems')}
        </h3>
      )}
      <div className="grid grid-cols-2 sm:grid-cols-3 md:grid-cols-3 lg:grid-cols-4 xl:grid-cols-5 2xl:grid-cols-6 gap-2.5 sm:gap-3">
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
              onPreview={(previewItem, anchorRect) => setPreview({ item: previewItem, anchorRect })}
            />
          );
        })}
      </div>
    </div>
  );
};
