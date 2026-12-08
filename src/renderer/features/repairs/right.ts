import type { RepairBridge } from './contracts'

/**
 * Founder, 08/12/2026: Repairs work like every other module and like Android.
 * The right of the person on shift is asked for when that person works on
 * repairs. Native answers from its own memory while the right holds. Neither
 * call stops the work: what comes next says itself when it may not run.
 */
export async function ensureRepairRight(repairs: Pick<RepairBridge, 'ensureRight'>): Promise<void> {
  try {
    await repairs.ensureRight({ opened: false })
  } catch {
    // As above.
  }
}

/** Somebody opened Repairs. Only a module answer opens what an earlier one left closed. */
export async function openRepairs(bridge: {
  repairs: Pick<RepairBridge, 'ensureRight'>
  modules: { fetchFromAdmin(): Promise<unknown> }
}): Promise<void> {
  try {
    if ((await bridge.repairs.ensureRight({ opened: true })) === 'closed') await bridge.modules.fetchFromAdmin()
  } catch {
    // As above.
  }
}
