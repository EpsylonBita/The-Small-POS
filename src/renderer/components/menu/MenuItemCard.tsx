import React, { useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useTheme } from '../../contexts/theme-context';
import { Plus, Minus, Settings2 } from 'lucide-react';
import { formatCurrency } from '../../utils/format';

interface CustomizationOption {
  id: string;
  name: string;
  price: number;
}

interface Customization {
  id: string;
  name: string;
  required: boolean;
  options: CustomizationOption[];
}

interface MenuItem {
  id: string;
  name: string;
  description: string;
  price: number;
  category: string;
  preparationTime: number;
  image?: string;
  is_customizable?: boolean;
  ingredients?: string[] | null;
  customizations?: Customization[];
}

interface MenuItemCardProps {
  item: MenuItem;
  orderType?: 'pickup' | 'delivery' | 'dine-in';
  onSelect: () => void;
  onQuickAdd?: (item: MenuItem, quantity: number) => void;
  previewId?: string;
  onPreview?: (card: HTMLElement) => void;
}

export const MenuItemCard: React.FC<MenuItemCardProps> = ({ item, onSelect, onQuickAdd, previewId, onPreview }) => {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const cardRef = useRef<HTMLDivElement>(null);
  const [quickQuantity, setQuickQuantity] = useState(1);
  const [showQuantitySelector, setShowQuantitySelector] = useState(false);
  const holdTimerRef = useRef<number | null>(null);
  const suppressNextClickRef = useRef(false);

  const clearHoldTimer = () => {
    if (holdTimerRef.current !== null) {
      window.clearTimeout(holdTimerRef.current);
      holdTimerRef.current = null;
    }
  };

  React.useEffect(() => () => {
    if (holdTimerRef.current !== null) window.clearTimeout(holdTimerRef.current);
  }, []);

  const handlePointerDown = (event: React.PointerEvent) => {
    clearHoldTimer();
    if (event.button !== 0 || !onPreview) return;
    suppressNextClickRef.current = false;
    holdTimerRef.current = window.setTimeout(() => {
      holdTimerRef.current = null;
      suppressNextClickRef.current = true;
      if (cardRef.current) onPreview(cardRef.current);
    }, 550);
  };

  const handlePointerEnd = () => {
    clearHoldTimer();
  };

  // For customizable items, always open the modal
  // For non-customizable items, add directly to cart with quantity 1
  const handleCardClick = () => {
    if (suppressNextClickRef.current) {
      suppressNextClickRef.current = false;
      return;
    }

    if (item.is_customizable) {
      onSelect();
    } else if (onQuickAdd) {
      onQuickAdd(item, 1); // Add directly to cart - quantity can be adjusted in cart
    } else {
      onSelect();
    }
  };

  const handleQuickAdd = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (onQuickAdd) {
      onQuickAdd(item, quickQuantity);
      setQuickQuantity(1);
      setShowQuantitySelector(false);
    }
  };

  const handleIncrement = (e: React.MouseEvent) => {
    e.stopPropagation();
    setQuickQuantity(prev => prev + 1);
  };

  const handleDecrement = (e: React.MouseEvent) => {
    e.stopPropagation();
    setQuickQuantity(prev => Math.max(1, prev - 1));
  };

  const handleCancelQuickAdd = (e: React.MouseEvent) => {
    e.stopPropagation();
    setQuickQuantity(1);
    setShowQuantitySelector(false);
  };

  return (
    <div
      ref={cardRef}
      onClick={handleCardClick}
      onPointerDown={handlePointerDown}
      onPointerUp={handlePointerEnd}
      onPointerCancel={handlePointerEnd}
      onPointerLeave={handlePointerEnd}
      data-customizable={item.is_customizable || undefined}
      aria-describedby={previewId}
      onContextMenu={event => event.preventDefault()}
      className="menu-product relative flex flex-col cursor-pointer"
      role="button"
      tabIndex={0}
      aria-label={`Select ${item.name}`}
      onKeyDown={(e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          if (!previewId) {
            suppressNextClickRef.current = false;
            handleCardClick();
          }
        }
      }}
    >
      {/* Quick Quantity Selector Overlay */}
      {showQuantitySelector && !item.is_customizable && (
        <div
          className={`absolute inset-0 rounded-xl flex flex-col items-center justify-center z-10 backdrop-blur-sm ${
            resolvedTheme === 'dark' ? 'bg-gray-800/95' : 'bg-white/95'
          }`}
          onClick={(e) => e.stopPropagation()}
        >
          <span className={`text-xs mb-2 font-medium ${
            resolvedTheme === 'dark' ? 'text-gray-300' : 'text-gray-600'
          }`}>
            {t('menu.item.quantity')}
          </span>
          <div className="flex items-center gap-2 mb-3">
            <button
              onClick={handleDecrement}
              className={`w-8 h-8 rounded-full flex items-center justify-center transition-all ${
                resolvedTheme === 'dark'
                  ? 'bg-gray-600 active:bg-gray-500 text-white'
                  : 'bg-gray-200 active:bg-gray-300 text-gray-700'
              }`}
            >
              <Minus size={16} />
            </button>
            <span className={`text-xl font-bold min-w-8 text-center ${
              resolvedTheme === 'dark' ? 'text-white' : 'text-gray-900'
            }`}>
              {quickQuantity}
            </span>
            <button
              onClick={handleIncrement}
              className={`w-8 h-8 rounded-full flex items-center justify-center transition-all ${
                resolvedTheme === 'dark'
                  ? 'bg-gray-600 active:bg-gray-500 text-white'
                  : 'bg-gray-200 active:bg-gray-300 text-gray-700'
              }`}
            >
              <Plus size={16} />
            </button>
          </div>
          <div className="flex gap-2">
            <button
              onClick={handleCancelQuickAdd}
              className="pos-raised px-3 py-1.5 rounded-lg text-xs font-medium transition-all bg-(--pos-s-surface-2) border border-(--pos-s-border) active:bg-(--pos-s-border) text-(--pos-s-fg)"
            >
              {t('common.actions.cancel')}
            </button>
            <button
              onClick={handleQuickAdd}
              className="pos-raised pos-raised--yellow px-3 py-1.5 rounded-lg text-xs font-medium bg-(--pos-s-yellow) active:bg-yellow-500 text-black transition-all"
            >
              {t('common.actions.add')} ({quickQuantity})
            </button>
          </div>
        </div>
      )}

      <h3 className="menu-product-name line-clamp-2 font-bold">{item.name}</h3>
      {item.description && (
        <p className="mt-1 line-clamp-2 text-sm leading-snug text-(--pos-s-muted)">
          {item.description}
        </p>
      )}

      <div className="mt-auto flex items-center justify-between gap-1.5 pt-2">
        <span className="menu-product-price tabular-nums">
          {item.is_customizable && <span className="text-sm font-medium">{t('menu.item.from')}</span>}
          {formatCurrency(item.price)}
        </span>
        <span
          className="menu-product-action"
          role="img"
          aria-label={item.is_customizable ? t('menu.item.customizable') : t('common.actions.add')}
        >
          {item.is_customizable
            ? <Settings2 size={17} aria-hidden="true" />
            : <Plus size={18} aria-hidden="true" />}
        </span>
      </div>
    </div>
  );
};
