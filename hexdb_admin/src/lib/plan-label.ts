/** The `plan` of a document query (see "Reading documents" in the manual). */
export interface DocumentPlan {
  /** Indexes used. Missing on a split lattice, whose plan lists each partition's own. */
  indexes?: string[]
  scanned?: number
  /** Null when the server withholds it (a sorted query by a role that sees only some rows or fields). */
  path?: string | null
  /** On a split lattice: each partition's part. */
  partitions?: { partition: number; plan?: DocumentPlan | null }[]
}

/** One line on how a query ran. "Full scan" only when the server says it was one. */
export function planLabel(plan: DocumentPlan): string {
  const read = (n?: number) => (n === undefined ? "" : ` · read ${n.toLocaleString()}`)
  if (plan.partitions) {
    const counts = plan.partitions.map((p) => p.plan?.scanned)
    const total = counts.every((n) => n !== undefined) ? counts.reduce<number>((sum, n) => sum + (n ?? 0), 0) : undefined
    return `${plan.partitions.length} partitions${read(total)}`
  }
  if (plan.indexes?.length) return `via ${plan.indexes.join(", ")}${read(plan.scanned)}`
  if (!plan.path) return "Execution details unavailable"
  const path = plan.path.replace(/^id\b/, "ID")
  return `${path[0].toUpperCase()}${path.slice(1)}${read(plan.scanned)}`
}
