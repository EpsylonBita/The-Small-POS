import React, { useState } from 'react';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import OrderTabsBar, { type TabId } from '../OrderTabsBar';

vi.mock('react-i18next', async () => {
  const { useTranslationEn } = await import('../../test/en-translate');
  return { useTranslation: useTranslationEn };
});

afterEach(cleanup);

function Tabs({ tables = false, rooms = false, services = false }) {
  const [activeTab, setTab] = useState<TabId>('orders');
  return (
    <OrderTabsBar activeTab={activeTab} onTabChange={setTab}
      orderCounts={{ orders: 0, delivered: 6, canceled: 0, rooms: 12 }}
      showTablesTab={tables} showRoomsTab={rooms} showServicesTab={services} />
  );
}

describe('Module-aware order tabs', () => {
  it('fits each combination of purchased tabs and keeps nonzero counts with their labels', () => {
    const { rerender } = render(<Tabs />);
    for (let mask = 0; mask < 8; mask++) {
      const tables = Boolean(mask & 1);
      const rooms = Boolean(mask & 2);
      const services = Boolean(mask & 4);
      rerender(<Tabs tables={tables} rooms={rooms} services={services} />);
      const tabs = screen.getAllByRole('tab');
      const names = ['Orders', 'Delivered', tables && 'Tables', rooms && 'Rooms', services && 'Services', 'Canceled'].filter(Boolean);
      expect(tabs.map(tab => tab.textContent?.replace(/\d+$/, ''))).toEqual(names);
      const strip = screen.getByRole('tablist');
      expect(strip.style.getPropertyValue('--tab-count')).toEqual(String(names.length));
      const counts = Array.from(strip.querySelectorAll('[data-order-tab-count]'), el => el.textContent);
      expect(counts).toEqual(rooms ? ['6', '12'] : ['6']);
    }
  });

  it('moves focus and selection together, skipping unavailable modules', () => {
    render(<Tabs rooms />);
    const tabs = screen.getAllByRole('tab');
    fireEvent.click(tabs[1]);
    expect(tabs[1]).toHaveAttribute('aria-selected', 'true');
    for (const [key, index] of [['ArrowRight', 2], ['End', 3], ['ArrowRight', 0], ['ArrowLeft', 3], ['Home', 0]] as const) {
      fireEvent.keyDown(screen.getByRole('tab', { selected: true }), { key });
      expect(screen.getByRole('tab', { selected: true })).toBe(tabs[index]);
      expect(tabs[index]).toHaveFocus();
      expect(tabs.filter(tab => tab.tabIndex === 0)).toEqual([tabs[index]]);
    }
  });
});
