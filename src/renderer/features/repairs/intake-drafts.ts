import { createContext, useContext, useSyncExternalStore } from 'react'
import type { IntakeDraft } from './RepairIntakeDialog'
import type { RepairIntent } from './navigation'

// Nothing is written to localStorage. Only the same terminal, actor and shift may
// resume, and the intake dialog rechecks the exact scope after loading settings.
export const RepairDraftOwner = createContext<string | null>(null)
export function draftOwner(organization: string | null | undefined, branch: string | null | undefined, actor: string | null) {
  return organization && branch && actor ? JSON.stringify([organization.toLowerCase(), branch.toLowerCase(), actor]) : null
}
export function draftScope(owner: string | null, scopeToken: string | null) {
  return owner && scopeToken ? JSON.stringify([owner, scopeToken]) : undefined
}

let drafts = new Map<RepairIntent, IntakeDraft>()
const listeners = new Set<() => void>()
function subscribe(listener: () => void) {
  listeners.add(listener)
  return () => { listeners.delete(listener) }
}

export const getPausedIntake = (intent: RepairIntent) => drafts.get(intent)

export function savePausedIntake(intent: RepairIntent, draft?: IntakeDraft) {
  drafts = new Map(drafts)
  if (draft) drafts.set(intent, draft)
  else drafts.delete(intent)
  listeners.forEach(listener => listener())
}

export function clearPausedIntakes() {
  drafts = new Map()
  listeners.forEach(listener => listener())
}

export function usePausedIntakes(scopeToken: string | null) {
  const scope = draftScope(useContext(RepairDraftOwner), scopeToken)
  const current = useSyncExternalStore(subscribe, () => drafts)
  if (!scope) return []
  return [...current].flatMap(([intent, draft]) => draft.scope === scope ? [{
    intent, model: draft.model, name: draft.customer?.displayName,
  }] : [])
}
