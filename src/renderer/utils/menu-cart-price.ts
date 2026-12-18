interface CartPriceTiers {
  price?: number | null;
  pickup_price?: number | null;
  delivery_price?: number | null;
  dine_in_price?: number | null;
}

interface CartIngredient {
  ingredient?: CartPriceTiers;
  quantity: number;
  isWithout?: boolean;
}

/** The price written by MenuModal when it adds or saves a menu line. */
export function priceMenuCartLine(
  item: CartPriceTiers,
  customizations: readonly CartIngredient[],
  quantity: number,
  orderType: string,
) {
  const getItemPrice = () => {
    if (orderType === 'pickup') return item.pickup_price ?? item.price ?? 0;
    if (orderType === 'delivery') return item.delivery_price ?? item.price ?? 0;
    if (orderType === 'dine-in') return item.dine_in_price ?? item.pickup_price ?? item.price ?? 0;
    return item.price ?? 0;
  };
  const basePrice = getItemPrice();
  const itemQuantity = quantity || 1;

  // Calculate customization price per item
  // customizations is an array of SelectedIngredient objects: { ingredient: Ingredient, quantity: number }
  // Only count ingredients that are NOT marked as "without"
  const customizationPrice = customizations.reduce((sum, c) => {
    // Skip "without" items - they don't add to price
    if (c.isWithout) return sum;

    // Get the ingredient price based on order type (three-tier pricing)
    const getIngredientPrice = () => {
      if (orderType === 'pickup') return c.ingredient?.pickup_price ?? c.ingredient?.price ?? 0;
      if (orderType === 'delivery') return c.ingredient?.delivery_price ?? c.ingredient?.price ?? 0;
      if (orderType === 'dine-in') return c.ingredient?.dine_in_price ?? c.ingredient?.pickup_price ?? c.ingredient?.price ?? 0;
      return c.ingredient?.price ?? 0;
    };
    const ingredientPrice = getIngredientPrice();

    return sum + (ingredientPrice * c.quantity);
  }, 0);
  const pricePerItem = basePrice + customizationPrice;

  return {
    basePrice, itemQuantity, pricePerItem,
    totalPriceWithQuantity: pricePerItem * itemQuantity,
  };
}
