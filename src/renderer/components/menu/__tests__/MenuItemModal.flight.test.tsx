import React from 'react';
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { MenuItem } from '../../../services/MenuService';
import { MenuItemModal } from '../MenuItemModal';

vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', t: (key: string) => key }),
}));
vi.mock('../../../services/MenuService', () => ({
  menuService: {
    getIngredients: async () => [
      { id: 'a', name: 'Olives', price: 2, flavor_type: 'savory' },
      { id: 'b', name: 'Feta', price: 3, flavor_type: 'savory' },
    ],
  },
}));
vi.mock('../../../utils/format', () => ({ formatCurrency: (value: number) => String(value) }));
vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ header, children, footer }: Record<string, React.ReactNode>) => (
    <>{header}{children}{footer}</>
  ),
}));
vi.mock('framer-motion', () => ({ motion: { span: () => null } }));
vi.mock('react-hot-toast', () => ({ toast: { success: vi.fn() } }));

const animateDescriptor = Object.getOwnPropertyDescriptor(Element.prototype, 'animate');

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  if (animateDescriptor) Object.defineProperty(Element.prototype, 'animate', animateDescriptor);
  else Reflect.deleteProperty(Element.prototype, 'animate');
});

async function openCustomizer(reduced = false) {
  vi.stubGlobal('matchMedia', () => ({ matches: reduced }));
  const flights: { ghost: HTMLElement; animation: Animation }[] = [];
  Object.defineProperty(Element.prototype, 'animate', {
    configurable: true,
    value(this: HTMLElement) {
      const animation = { cancel: vi.fn() } as unknown as Animation;
      if (this.matches('.ingredient-flight')) flights.push({ ghost: this, animation });
      return animation;
    },
  });
  const onAddToCart = vi.fn();
  const { container, unmount } = render(
    <MenuItemModal
      isOpen
      onClose={vi.fn()}
      onAddToCart={onAddToCart}
      menuItem={{ id: 'product', name: 'Salad', price: 10 } as MenuItem}
    />,
  );
  await screen.findByText('Olives');
  const card = container.querySelector<HTMLElement>('[data-ingredient-id="a"]')!;
  return { container, unmount, card, flights, onAddToCart };
}

describe('ingredient selection feedback', () => {
  it('commits immediately and cleans up independent rapid flights, including an undo', async () => {
    const { card, container, flights, onAddToCart } = await openCustomizer();
    expect(flights).toHaveLength(0);
    fireEvent.click(within(card).getByLabelText('common.actions.add'));
    fireEvent.click(within(card).getByLabelText('common.actions.increase'));
    fireEvent.click(screen.getByRole('button', { name: /Feta/ }), { detail: 0 });
    expect(flights.map(({ ghost }) => ghost.querySelector('.ingredient-name')?.textContent?.replace(/\s+/g, ' ').trim())).toEqual(['Olives', 'Olives', 'Feta']);
    expect(flights[0].ghost).toHaveClass('ingredient-choice');
    expect(flights[0].ghost.querySelector('.ingredient-price')).toHaveTextContent('+2');
    expect(flights[0].ghost.querySelector('.ingredient-control')).toBeTruthy();
    expect(flights[0].ghost.inert).toBe(true);
    expect(flights[1].ghost.querySelector('.ingredient-stepper')).toBeTruthy();
    expect(container.querySelectorAll('[data-ingredient-entry]')).toHaveLength(2);
    expect(container.querySelector('[data-ingredient-entry="a"]')?.textContent).toContain('×2');

    flights[0].animation.onfinish?.call(flights[0].animation, {} as AnimationPlaybackEvent);
    expect(container.querySelectorAll('.ingredient-flight')).toHaveLength(2);
    fireEvent.click(screen.getByRole('button', { name: 'common.actions.remove Feta' }));
    expect(container.querySelectorAll('.ingredient-flight')).toHaveLength(1);
    expect(flights[2].ghost.isConnected).toBe(false);
    fireEvent.click(screen.getByText('menu.itemModal.addToCart'));
    expect(onAddToCart).toHaveBeenCalledTimes(1);
    expect(onAddToCart.mock.calls[0][2]).toEqual([
      expect.objectContaining({ ingredient: expect.objectContaining({ id: 'a' }), quantity: 2 }),
    ]);
  });

  it('keeps the immediate selection with reduced motion and never creates a flight', async () => {
    const { container, flights } = await openCustomizer(true);
    fireEvent.click(screen.getByRole('button', { name: /Olives/ }));
    expect(container.querySelector('[data-ingredient-entry="a"]')).toBeTruthy();
    expect(flights).toHaveLength(0);
    expect(container.querySelector('.ingredient-flight')).toBeNull();
  });

  it('removes in-progress feedback on dismissal', async () => {
    const { unmount, flights } = await openCustomizer();
    fireEvent.click(screen.getByRole('button', { name: /Olives/ }));
    expect(flights[0].ghost.isConnected).toBe(true);
    unmount();
    expect(flights[0].ghost.parentNode).toBeNull();
  });
});
