import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const projectRoot = process.cwd();
const readSource = (...segments: string[]) =>
  readFileSync(path.join(projectRoot, ...segments), 'utf8');

test('customer address forms expose reusable floor presets without removing manual entry', () => {
  const addCustomer = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'AddCustomerModal.tsx',
  );
  const addAddress = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'AddNewAddressModal.tsx',
  );
  const presetPicker = readSource(
    'src',
    'renderer',
    'components',
    'forms',
    'FloorPresetPicker.tsx',
  );

  assert.match(addCustomer, /<FloorPresetPicker[\s\S]*value=\{formData\.floorNumber\}/);
  assert.match(addAddress, /<FloorPresetPicker[\s\S]*value=\{formData\.floorNumber\}/);
  assert.match(presetPicker, /BASEMENT|basement/i);
  assert.match(presetPicker, /GROUND|ground/i);
  assert.match(presetPicker, /type="text"/);
  // Founder 31/10: one row of solid picks; the selection is the kit's.
  assert.match(presetPicker, /grid-cols-\[1\.5fr_1\.5fr_repeat\(6,1fr\)\]/);
  assert.match(presetPicker, /'border-\(--pos-s-sel-bg\) bg-\(--pos-s-sel-bg\) text-\(--pos-s-sel-fg\)'/);
});

test('delivery customer forms require floor and ringer name and preserve saved address context', () => {
  const customerInfo = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'CustomerInfoModal.tsx',
  );
  const addCustomer = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'AddCustomerModal.tsx',
  );
  const editCustomer = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'EditCustomerInfoModal.tsx',
  );
  const deliveryValidation = readSource(
    'src',
    'renderer',
    'components',
    'delivery',
    'DeliveryValidationComponent.tsx',
  );

  for (const source of [customerInfo, addCustomer, editCustomer]) {
    assert.match(source, /floorRequired/);
    assert.match(source, /nameOnRingerRequired/);
  }
  assert.match(customerInfo, /initialAddress=\{customerInfo\.address\}/);
  assert.match(deliveryValidation, /addressInput:\s*initialAddress/);
  assert.match(deliveryValidation, /required\s+aria-required="true"/);
});

test('payment checkout treats tip as an auditable addition, not a payment method', () => {
  const paymentModal = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'PaymentModal.tsx',
  );
  const tipModal = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'TipModal.tsx',
  );

  assert.match(paymentModal, /<TipModal/);
  assert.match(paymentModal, /payableTotal/);
  assert.match(paymentModal, /tipAmount:\s*tipSelection\?\.amount/);
  assert.match(paymentModal, /tipRecipientRole:\s*tipSelection\?\.recipientRole/);
  assert.doesNotMatch(
    paymentModal,
    /type PaymentMethodSelection[^;]*tip/,
    'tip must not be represented as a tender type',
  );
  assert.match(tipModal, /\[5,\s*10,\s*15,\s*20\]/);
  assert.match(tipModal, /recipientRole/);
  assert.match(tipModal, /driver/);
  assert.match(tipModal, /waiter/);
  assert.match(tipModal, /cashier/);
});

test('tip controls have raised touch depth and role-colored icons in both themes', () => {
  const tipModal = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'TipModal.tsx',
  );
  const glassStyles = readSource(
    'src',
    'renderer',
    'styles',
    'glassmorphism.css',
  );

  // founder 11/11/2026: neutral choices get their depth/press response from the glass kit.
  assert.match(tipModal, /const tipChoiceButtonBaseClass =\s*'rounded-xl border transition-all focus-visible:outline-2 focus-visible:outline-yellow-400'/);
  assert.match(tipModal, /pos-glass-field/);
  assert.match(tipModal, /pos-glass-tap-card/);
  assert.match(tipModal, /min-h-touch text-sm font-bold/);
  assert.match(glassStyles, /button\.pos-glass-field:is\(:active, \[data-pressed\]\):not\(:disabled\)[\s\S]*?box-shadow: var\(--pos-s-depth-press\)/);
  assert.match(glassStyles, /\.pos-glass-tap-card:is\(:active, \[data-pressed\]\):not\(:disabled\)[\s\S]*?translate: 0 1px/);
  assert.match(tipModal, /cashier:\s*'tip-recipient-icon-cashier'/);
  assert.match(tipModal, /waiter:\s*'tip-recipient-icon-waiter'/);
  assert.match(tipModal, /driver:\s*'tip-recipient-icon-driver'/);
  for (const role of ['waiter', 'cashier', 'driver']) {
    assert.match(
      glassStyles,
      new RegExp(`\\.tip-recipient-icon-${role} \\{\\s*color: #[0-9a-f]{6} !important;`),
      `${role} icon should keep an explicit color despite the global cool-color remap`,
    );
    assert.match(
      glassStyles,
      new RegExp(`\\.dark \\.liquid-glass-modal-shell \\.tip-recipient-icon-${role}`),
      `${role} icon should have a dark-theme color`,
    );
  }
  const css = readSource('src', 'renderer', 'components', 'modals', 'payment-glass.css');
  assert.match(tipModal, /footer=\{\([\s\S]*?className="tip-totals"[\s\S]*?className="payment-glass-footer/);
  assert.match(css, /\.payment-glass-footer button \{[^}]*box-shadow: var\(--pay-edge\)/);
  assert.match(css, /\.tip-recipient\[aria-pressed="true"\] \{ border-color: var\(--pos-s-yellow\)/);
  assert.doesNotMatch(tipModal, /<span className="rounded-xl bg-white\/10 p-2">/);
});

test('all new-order paths persist tip financials and recipient attribution', () => {
  for (const relativePath of [
    ['src', 'renderer', 'components', 'OrderDashboard.tsx'],
    ['src', 'renderer', 'components', 'OrderFlow.tsx'],
    ['src', 'renderer', 'pages', 'NewOrderPage.tsx'],
  ]) {
    const source = readSource(...relativePath);
    assert.match(source, /tip_amount:\s*tipAmount/);
    assert.match(source, /tipAmount/);
    assert.match(source, /tipRecipientRole/);
    assert.match(source, /tipRecipientStaffId/);
  }
});

test('OrderService preserves order tip fields in both native and Admin API create payloads', () => {
  const orderService = readSource('src', 'services', 'OrderService.ts');

  assert.match(
    orderService,
    /tipAmount:\s*orderDataAny\.tipAmount\s*\?\?\s*orderDataAny\.tip_amount\s*\?\?\s*0/,
    'native order normalization must keep the tip that is already included in totalAmount',
  );
  assert.match(
    orderService,
    /tip_amount:\s*orderDataAny\.tip_amount\s*\?\?\s*orderDataAny\.tipAmount\s*\?\?\s*0/,
    'native order normalization must emit the snake_case tip consumed by Rust',
  );
  assert.match(
    orderService,
    /const apiPayload:[\s\S]*?tip_amount:\s*orderDataAny\.tip_amount\s*\?\?\s*orderDataAny\.tipAmount\s*\?\?\s*0/,
    'Admin API fallback must receive the same tip as native checkout',
  );
});

test('menu surface remains suppressed from payment selection through completion', () => {
  const menuModal = readSource(
    'src',
    'renderer',
    'components',
    'modals',
    'MenuModal.tsx',
  );

  assert.match(menuModal, /type CheckoutPhase = ['"]editing['"] \| ['"]payment['"] \| ['"]finishing['"]/);
  assert.match(menuModal, /setCheckoutPhase\(['"]finishing['"]\)/);
  assert.match(menuModal, /isOpen=\{isOpen && checkoutPhase === ['"]editing['"]\}/);
  assert.match(
    menuModal,
    /if \(checkoutPhase === ['"]payment['"]\) \{\s*setCheckoutPhase\(['"]editing['"]\)/,
  );
  const closeStart = menuModal.indexOf('const requestClose = useCallback(');
  const clearIndex = menuModal.indexOf('await draftPersistence.clear(false);', closeStart);
  const closeGuard = menuModal.slice(closeStart, clearIndex);
  assert.ok(closeStart >= 0 && clearIndex > closeStart, 'editable dismissal must persist its tombstone');
  assert.match(closeGuard, /if \([^\n]*editSubmissionInFlight\.current[^\n]*checkoutPhase !== ['"]editing['"]\) return;/,
    'the phase and in-flight guards precede every durable dismissal');
  assert.match(closeGuard, /if \(draftPersistence\.isPending\(\) && draftPersistence\.error === 'draftSaveFailed'\) return;/,
    'a confirmed submission held only in memory cannot be discarded');
  assert.match(menuModal, /if \(checkoutPhase === ['"]editing['"]\) void requestClose\(\);/,
    'payment and finishing surface animation callbacks cannot dismiss the checkout');
});
