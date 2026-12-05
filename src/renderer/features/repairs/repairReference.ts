/** Staff see only the sequence. The original reference stays available for search and slips. */
export function shortRepairReference(...references: (string | null | undefined)[]): string | null {
  for (const reference of references) {
    const sequence = reference?.trim().match(/(?:^|-)(\d{1,6})$/)?.[1]
    if (sequence) return `#${Number(sequence)}`
  }
  return null
}

/** Expand a displayed #reference while preserving ordinary search terms. */
export function repairSearchQuery(search: string): string {
  const trimmed = search.trim()
  const sequence = trimmed.match(/^#(\d{1,6})$/)?.[1]
  return sequence ? `-${sequence.padStart(6, '0')}` : trimmed
}
