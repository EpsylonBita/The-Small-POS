import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

// The live Tables grid reached from the sidebar opens TablesPage's local
// StatusChangeModal, not TableActionModal. This guards that the actual component on
// that path renders as an app-level modal that dims the full shell.
const pageSource = readFileSync(
  path.join(process.cwd(), 'src', 'renderer', 'pages', 'TablesPage.tsx'),
  'utf8',
);

test('TablesPage StatusChangeModal mounts through an app-level portal', () => {
  // It must portal to document.body so the backdrop covers the full POS shell
  // (sidebar + outer shell) instead of being clipped by the page/grid container.
  assert.match(pageSource, /import \{ createPortal \} from 'react-dom';/);
  assert.match(pageSource, /const modalContent = \(/);
  assert.match(pageSource, /return createPortal\(modalContent, document\.body\);/);

  // The full-viewport fixed scrim is preserved.
  assert.match(pageSource, /className="fixed inset-0 z-1200(?![\w.-])/);
  assert.match(pageSource, /\bpos-glass-scrim\b/);
  assert.match(pageSource, /\bliquid-glass-modal-shell\b/);

  // A no-document guard falls back to an inline render instead of throwing.
  assert.match(pageSource, /typeof document === 'undefined' \|\| !document\.body/);
});

test('TablesPage StatusChangeModal overlay stacks above the sidebar and FAB, not on z-50', () => {
  // A portal alone is insufficient: with z-50 the backdrop ties the sidebar (z-50) and
  // loses to the FAB (z-[900]). The wrapper must use a POS app-modal z-index above both.
  const overlay = pageSource.match(/className="fixed inset-0 (z-\d+|z-50)/);
  assert.ok(overlay, 'StatusChangeModal overlay wrapper className not found');
  assert.notEqual(overlay[1], 'z-50', 'overlay must not stay on the z-50 sidebar layer');

  const zMatch = overlay[1].match(/z-(\d+)/);
  assert.ok(zMatch, `overlay z-index must be an explicit app-modal layer, got "${overlay[1]}"`);
  const z = Number(zMatch[1]);
  assert.ok(z > 900, `overlay z-index ${z} must be above the FAB layer (z-900)`);
  assert.ok(z > 50, `overlay z-index ${z} must be above the sidebar layer (z-50)`);
});

const localesDir = path.join(process.cwd(), 'src', 'locales');
const loadOrderCreationDisabled = (lng: string): string | undefined =>
  JSON.parse(readFileSync(path.join(localesDir, `${lng}.json`), 'utf8')).settings?.terminal
    ?.messages?.orderCreationDisabled;

const newOrderSource = readFileSync(
  path.join(process.cwd(), 'src', 'renderer', 'pages', 'NewOrderPage.tsx'),
  'utf8',
);

test('TablesPage gates the StatusChangeModal New Order action with the orderCreation feature', () => {
  // The terminal gate must derive from the established useFeatures hook.
  assert.match(pageSource, /import \{ useFeatures \} from '\.\.\/hooks\/useFeatures';/);
  assert.match(pageSource, /isFeatureEnabled\('orderCreation'\)/);
  // The modal receives the gate and disables only true new-order attempts.
  assert.match(pageSource, /canCreateOrders=\{canCreateOrders\}/);
  assert.match(pageSource, /const isNewOrderActionDisabled = !table\.currentOrderId && !featuresLoading && !canCreateOrders;/);
  assert.match(pageSource, /disabled=\{isNewOrderActionDisabled\}/);
  assert.match(pageSource, /aria-disabled=\{isNewOrderActionDisabled\}/);
});

test('TablesPage New Order short-circuits before navigating when order creation is disabled', () => {
  const start = pageSource.indexOf('const handleNewOrder = useCallback');
  assert.ok(start > -1, 'handleNewOrder not found');
  const slice = pageSource.slice(start, start + 1000);

  const guardIdx = slice.indexOf('if (!featuresLoading && !canCreateOrders)');
  const navIdx = slice.indexOf('navigate(`/new-order');
  assert.ok(guardIdx > -1, 'handleNewOrder must guard on canCreateOrders');
  assert.ok(navIdx > -1, 'navigate to /new-order not found in handleNewOrder');
  assert.ok(guardIdx < navIdx, 'the gate guard must precede navigation');

  // The disabled message uses the localized key, not a hardcoded English-only string.
  assert.match(pageSource, /settings\.terminal\.messages\.orderCreationDisabled/);
  assert.match(slice, /toast\.error\(orderCreationDisabledMessage\)/);
});

test('TablesPage View Order opens the existing table check, not a blank new order', () => {
  // An occupied table (currentOrderId present) must open the existing
  // TableCheckManagerModal flow (current items + total), never /new-order.
  assert.match(
    pageSource,
    /import \{ TableCheckManagerModal \} from '\.\.\/components\/tables\/TableCheckManagerModal';/,
  );

  const start = pageSource.indexOf('const handleNewOrder = useCallback');
  const slice = pageSource.slice(start, start + 1200);
  const viewIdx = slice.indexOf('if (table.currentOrderId)');
  const openCheckIdx = slice.indexOf('setShowCheckManager(true)');
  const navIdx = slice.indexOf('navigate(`/new-order');
  assert.ok(viewIdx > -1, 'handleNewOrder must branch on an existing currentOrderId');
  assert.ok(openCheckIdx > -1, 'the existing-order branch must open the check manager');
  // The view-order branch (and its early return) precedes the new-order navigation.
  assert.ok(viewIdx < openCheckIdx && openCheckIdx < navIdx, 'view-order must precede new-order navigation');

  // The check manager is rendered for occupied tables; available tables still navigate.
  assert.match(pageSource, /<TableCheckManagerModal/);
  assert.match(pageSource, /isOpen=\{showCheckManager\}/);
  assert.match(pageSource, /table=\{checkManagerTable\}/);

  // Label/handler stay aligned: the quick action flips to viewOrder when an order exists.
  assert.match(
    pageSource,
    /table\.currentOrderId \? t\('tables\.actions\.viewOrder'[\s\S]*?: t\('tables\.actions\.newOrder'/,
  );
});

test('terminal order-creation-disabled message is localized in every POS locale', () => {
  const en = loadOrderCreationDisabled('en');
  for (const lng of ['en', 'el', 'de', 'fr', 'it', 'sq']) {
    const value = loadOrderCreationDisabled(lng);
    assert.equal(typeof value, 'string', `${lng}.settings.terminal.messages.orderCreationDisabled missing`);
    assert.ok((value as string).length > 0, `${lng} order-creation-disabled value is empty`);
  }
  // Greek must be a real translation, not an echo of the English fallback.
  const el = loadOrderCreationDisabled('el');
  assert.notEqual(el, en, 'el order-creation-disabled must be translated');
  assert.doesNotMatch(el as string, /Order creation is disabled/);
});

test('NewOrderPage references the valid localized terminal key, not the missing one that leaked English', () => {
  // Root cause of the English leak: t('terminal.messages.featureDisabled', ...) pointed at a
  // non-existent path (top-level terminal.messages only has mobileWaiterInfo), so the default
  // English string surfaced. It must use the real localized key instead.
  assert.match(newOrderSource, /settings\.terminal\.messages\.orderCreationDisabled/);
  assert.doesNotMatch(newOrderSource, /t\('terminal\.messages\.featureDisabled'/);
});

// Item D1 (30/09/2026): a status that releases a table (the server frees it
// and ends its session, leaving an order that owes money open) asks first:
// collect, cancel with a reason and the manager's approval, or keep an open
// tab. Releasing used to leave the order to linger as an orphan.
test('every table release asks first when the order still owes money', () => {
  assert.match(pageSource, /const TABLE_RELEASE_STATUSES[\s\S]{0,200}'available',\s*'cleaning',\s*'maintenance'/);
  assert.match(
    pageSource,
    /if \(table && TABLE_RELEASE_STATUSES\.has\(status\)\) \{\s*await guardTableRelease\(table, applyStatus\);/,
  );
  assert.match(pageSource, /\{tableReleaseModal\}\s*\{tableReleaseApprovalModal\}/);

  const dashboard = readFileSync(
    path.join(process.cwd(), 'src', 'renderer', 'components', 'OrderDashboard.tsx'),
    'utf8',
  );
  const setAvailable = dashboard.slice(
    dashboard.indexOf('const handleTableSetAvailable = useCallback('),
    dashboard.indexOf('// Handle reservation form submission'),
  );
  assert.match(setAvailable, /await guardTableRelease\(table, async \(\) => \{\s*const success = await updateTableStatus\(table\.id, "available"\);/);
  // Reservation releases go through the same question.
  assert.equal(
    (dashboard.match(/await guardTableRelease\(/g) ?? []).length >= 4,
    true,
    'set available, stale reservation, no-show and cancelled reservation',
  );
  assert.doesNotMatch(
    dashboard,
    /await updateTableStatus\(selectedTable\.id, "available", \{ __release: true \}\);/,
    'no reservation release bypasses the question',
  );

  const check = readFileSync(
    path.join(process.cwd(), 'src', 'renderer', 'components', 'tables', 'TableCheckManagerModal.tsx'),
    'utf8',
  );
  // The check can cancel an owing order explicitly, with a reason and approval.
  assert.match(check, /secondaryModal === 'cancel-order'/);
  const cancelStart = check.indexOf('const cancelOrderFromCheck = async (');
  const cancelEnd = check.indexOf('emitCanonicalTableCancellation(result,', cancelStart);
  assert.ok(cancelStart >= 0 && cancelEnd > cancelStart, 'approved cancellation must precede canonical release notification');
  const cancel = check.slice(cancelStart, cancelEnd);
  assert.match(cancel, /if \(!orderId \|\| !tableSessionId \|\| !reason\.trim\(\) \|\| !cancelPlan\) \{\s*return;/);
  assert.match(cancel, /await runCancelApproval\(\{\s*scope: 'cash_drawer_control',\s*action: \(managerPin\) => \{/);
  assert.match(cancel, /previous\.reason !== reason \|\| previous\.channel !== returnChannel/);
  assert.match(cancel, /throw new Error\('CANCELLATION_REQUEST_CONFLICT'\)/);
  assert.match(cancel, /return getBridge\(\)\.orders\.cancelWithApproval\(\{ orderId, reason, tableSessionId, managerPin,\s*\.\.\.tableCancellationFields\(cancelPlan, returnChannel\) \}\)/);
  const cancellation = readFileSync(path.join(process.cwd(), 'src', 'renderer', 'services', 'TableManualCancellation.ts'), 'utf8');
  assert.match(cancellation, /clientEventId: plan\.requestId/);
  assert.match(cancellation, /manualCancellation: \{ generation: plan\.generation, returnChannel: returnChannel \?\? 'cash_drawer' \}/);
  assert.match(cancellation, /if \(plan\.requiresReturn && !returnChannel\) throw new Error\('CANCELLATION_RETURN_CHANNEL_REQUIRED'\)/);
});
