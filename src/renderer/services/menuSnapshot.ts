import { offEvent, onEvent } from '../../lib';
import { getCachedTerminalCredentials } from './terminal-credentials';

// The native monitor and manual sync emit two notifications in opposite orders.
// Use the content hash from a completed sync, never the monitor's digest timestamp.
type MenuChange = { success?: boolean; updated?: boolean; version?: string };
type Snapshot = { scope: { key: string }; version?: string };
let snapshot: Snapshot | undefined;
let lastChange: MenuChange | undefined;

export function resetMenuSnapshot(): void {
  snapshot = undefined;
  lastChange = undefined;
}

export function currentMenuSnapshot(): Snapshot {
  const identity = getCachedTerminalCredentials();
  const key = JSON.stringify([identity?.organizationId, identity?.branchId, identity?.terminalId]);
  if (snapshot?.scope.key !== key) {
    snapshot = { scope: { key } };
    lastChange = undefined;
  }
  return snapshot;
}

export function observeMenuSync(change?: MenuChange): Snapshot {
  const current = currentMenuSnapshot();
  if (change?.success === false) return current;
  // Local availability edits have no version. All listeners see the same payload.
  if (change && change === lastChange) return current;
  lastChange = change;
  const version = typeof change?.version === 'string' ? change.version.trim() : undefined;
  // "Unchanged" means unchanged in SQLite. Another native refresh may have
  // updated that database since the renderer last read it.
  if (change?.updated === false && !version) return current;
  if (version && current.version === version) return current;
  snapshot = { scope: current.scope, version };
  return snapshot;
}

export function subscribeToMenuSnapshot(refresh: () => void): () => void {
  let seen = currentMenuSnapshot();
  let active = true;
  const checkSnapshot = (next: Snapshot) => {
    if (!active || next === seen) return;
    seen = next;
    refresh();
  };
  const handleMenuSync = (change?: MenuChange) => checkSnapshot(observeMenuSync(change));
  // Wait for the app's credential listeners, independent of subscription order.
  const handleIdentity = () => queueMicrotask(() => checkSnapshot(currentMenuSnapshot()));
  const handleVersion = (event: Event) => handleMenuSync((event as CustomEvent).detail?.change);
  onEvent('menu:sync', handleMenuSync);
  onEvent('terminal-config-updated', handleIdentity);
  onEvent('terminal-credentials-updated', handleIdentity);
  window.addEventListener('menu-sync:refreshed', handleVersion);
  return () => {
    active = false;
    offEvent('menu:sync', handleMenuSync);
    offEvent('terminal-config-updated', handleIdentity);
    offEvent('terminal-credentials-updated', handleIdentity);
    window.removeEventListener('menu-sync:refreshed', handleVersion);
  };
}
