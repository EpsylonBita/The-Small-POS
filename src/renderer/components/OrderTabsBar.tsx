import React, { useLayoutEffect, useMemo, useRef } from 'react';
import './OrderTabsBar.css';
import { motion } from 'framer-motion';
import { useTranslation } from 'react-i18next';

export type TabId = 'orders' | 'delivered' | 'canceled' | 'tables' | 'rooms' | 'services';

interface TabConfig<Id extends string = TabId> {
  id: Id;
  label: string;
  count?: number;
}

interface OrderTabsBarProps {
  activeTab: TabId;
  onTabChange: (tab: TabId) => void;
  orderCounts: {
    orders: number;
    delivered: number;
    canceled: number;
    tables?: number;
    rooms?: number;
    services?: number;
  };
  /** Whether to show the Tables tab (requires Tables module) */
  showTablesTab?: boolean;
  /** Whether to show the Rooms hub tab (requires Rooms module) */
  showRoomsTab?: boolean;
  /** Whether to show the Services hub tab (requires Appointments/Service Catalog module) */
  showServicesTab?: boolean;
}

const OrderTabsBar: React.FC<OrderTabsBarProps> = React.memo(
  ({
    activeTab,
    onTabChange,
    orderCounts,
    showTablesTab = false,
    showRoomsTab = false,
    showServicesTab = false,
  }) => {
    const { t } = useTranslation();

    const tabs = useMemo(() => {
      const allTabs: TabConfig[] = [
        {
          id: 'orders',
          label: t('dashboard.tabs.orders', 'Orders'),
          count: orderCounts.orders,
        },
      ];

      // Completion history covers every order type, regardless of acquired modules.
      allTabs.push({
        id: 'delivered',
        label: t('dashboard.tabs.delivered', 'Delivered'),
        count: orderCounts.delivered,
      });

      // Add Tables tab only if Tables module is acquired
      if (showTablesTab) {
        allTabs.push({
          id: 'tables',
          label: t('dashboard.tabs.tables', 'Tables'),
          count: orderCounts.tables || 0,
        });
      }

      // Add Rooms hub tab only if Rooms module is acquired (Round 236 IA migration)
      if (showRoomsTab) {
        allTabs.push({
          id: 'rooms',
          label: t('dashboard.tabs.rooms', 'Rooms'),
          count: orderCounts.rooms || 0,
        });
      }

      // Add Services hub tab only if Appointments/Service Catalog module is acquired
      if (showServicesTab) {
        allTabs.push({
          id: 'services',
          label: t('dashboard.tabs.services', 'Services'),
          count: orderCounts.services || 0,
        });
      }

      // Canceled tab is always shown
      allTabs.push({
        id: 'canceled',
        label: t('dashboard.tabs.canceled', 'Canceled'),
        count: orderCounts.canceled,
      });

      return allTabs;
    }, [orderCounts, showTablesTab, showRoomsTab, showServicesTab, t]);

    return <DashboardTabStrip tabs={tabs} activeTab={activeTab} onTabChange={onTabChange}
      label={t('dashboard.tabs.tablistLabel', 'Order status tabs')} />;
  }
);

interface DashboardTabStripProps<Id extends string> {
  tabs: ReadonlyArray<TabConfig<Id>>;
  activeTab: Id;
  onTabChange: (id: Id) => void;
  label: string;
  panelId?: string;
  /** Add the POS drag and edge fades for long category lists. */
  scrollRow?: boolean;
}

export function DashboardTabStrip<Id extends string>({
  tabs, activeTab, onTabChange, label, panelId, scrollRow = false,
}: DashboardTabStripProps<Id>) {
  const { t } = useTranslation();
  const stripRef = useRef<HTMLDivElement>(null);
  const selectedRef = useRef<HTMLButtonElement>(null);
  // Counts, locale, retail tools and module availability can all resize this strip.
  // Scroll only the strip, never the dashboard or its parent routes.
  useLayoutEffect(() => {
    const strip = stripRef.current;
    const selected = selectedRef.current;
    if (!strip || !selected) return;
    const reveal = () => {
      if (strip.scrollWidth <= strip.clientWidth) return;
      const bounds = strip.getBoundingClientRect();
      const tab = selected.getBoundingClientRect();
      if (tab.left < bounds.left) strip.scrollLeft += tab.left - bounds.left - 6;
      else if (tab.right > bounds.right) strip.scrollLeft += tab.right - bounds.right + 6;
    };
    reveal();
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(reveal);
    observer.observe(strip);
    strip.querySelectorAll('[role="tab"]').forEach(button => observer.observe(button));
    return () => observer.disconnect();
  }, [activeTab, tabs.length]);

  return (
    <motion.div
      ref={stripRef}
      layoutScroll
      role="tablist"
      aria-label={label}
      className={`order-tab-strip scrollbar-hide touch-pan-x${scrollRow ? ' pos-scroll-row' : ''}`}
      style={{ '--tab-count': tabs.length } as React.CSSProperties}
    >
      {tabs.map((tab, index) => (
        <button
          key={tab.id}
          ref={activeTab === tab.id ? selectedRef : undefined}
          type="button"
          role="tab"
          aria-controls={panelId}
          id={panelId && panelId + tab.id}
          aria-selected={activeTab === tab.id}
          tabIndex={activeTab === tab.id || (!activeTab && index === 0) ? 0 : -1}
          aria-label={tab.count == null ? tab.label :
            activeTab === tab.id
              ? t('dashboard.tabs.selectedTab', {
                  label: tab.label,
                  value: tab.count,
                  defaultValue: '{{label}} {{value}} — Selected',
                })
              : t('dashboard.tabs.tab', {
                  label: tab.label,
                  value: tab.count,
                  defaultValue: '{{label}} {{value}}',
                })
          }
          onClick={() => onTabChange(tab.id)}
          onKeyDown={event => {
            const last = tabs.length - 1;
            const next = event.key === 'Home' ? 0 : event.key === 'End' ? last
              : event.key === 'ArrowLeft' ? (index || tabs.length) - 1
              : event.key === 'ArrowRight' ? (index + 1) % tabs.length : null;
            if (next === null || next === index) return;
            event.preventDefault();
            stripRef.current?.querySelectorAll<HTMLButtonElement>('[role="tab"]')[next]?.focus({ preventScroll: true });
            onTabChange(tabs[next].id);
          }}
          className="order-tab flex-1 min-w-max relative active:scale-95"
        >
          {activeTab === tab.id && (
            <motion.span
              layoutId="order-tabs-indicator"
              aria-hidden="true"
              transition={{ duration: 0.32, ease: [0.22, 0.85, 0.22, 1] }}
              className="order-tab-gold absolute inset-0 bg-(--pos-s-sel-bg)"
            />
          )}
          <span className="order-tab-label">
            {tab.label}
            {tab.count != null && tab.count > 0 && (
              <span data-order-tab-count className="tabular-nums">{tab.count}</span>
            )}
          </span>
        </button>
      ))}
    </motion.div>
  );
}

export default OrderTabsBar;
