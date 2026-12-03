import { IconAlertTriangle } from "@tabler/icons-react"

import { Badge } from "@/components/ui/badge"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import type { PlanNode } from "@/lib/api"

interface Row {
  node: PlanNode
  depth: number
}

function flatten(node: PlanNode, depth = 0, out: Row[] = []): Row[] {
  out.push({ node, depth })
  for (const child of node.children ?? []) flatten(child, depth + 1, out)
  return out
}

function formatMs(ms: number | undefined): string {
  if (ms === undefined) return ""
  return ms < 10 ? `${ms.toFixed(2)} ms` : `${Math.round(ms).toLocaleString()} ms`
}

/** An estimate 10 times off, either way: the planner guessed wrong, often a missing index. */
function misestimated(node: PlanNode): boolean {
  if (node.estimated_rows === undefined || node.rows === undefined) return false
  const estimated = Math.max(node.estimated_rows, 1)
  const actual = Math.max(node.rows, 1)
  return estimated / actual >= 10 || actual / estimated >= 10
}

/**
 * A query plan as a table: each operator under the one that uses it, with the rows expected and
 * produced, and its share of the time.
 */
export function QueryPlan({ plan, analyzed }: { plan: PlanNode; analyzed: boolean }) {
  const rows = flatten(plan)
  const total = plan.millis ?? Math.max(0, ...rows.map((r) => r.node.millis ?? 0))
  return (
    <div className="flex h-full flex-col">
      <div className="text-muted-foreground border-b px-4 py-1.5 text-xs">
        {analyzed
          ? "Ran the statement: rows and time are what each step did. Reads run first, so a scan's time is its read."
          : "Estimates only: the statement didn't run."}{" "}
        Estimated rows are what the indexes leave to read, or every document without one.
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Operator</TableHead>
              <TableHead className="text-right">Estimated</TableHead>
              <TableHead className="text-right">Rows</TableHead>
              <TableHead className="w-48">Time</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map(({ node, depth }, i) => (
              <TableRow key={i}>
                <TableCell className="max-w-[28rem] whitespace-normal">
                  <div style={{ paddingLeft: `${depth * 1.25}rem` }}>
                    <span className="font-medium">{node.op}</span>
                    {node.loops && node.loops > 1 ? (
                      <Badge variant="outline" className="ml-2 h-4 px-1 font-mono text-[10px]">
                        ×{node.loops.toLocaleString()}
                      </Badge>
                    ) : null}
                    {node.detail && <div className="text-muted-foreground font-mono text-xs break-all">{node.detail}</div>}
                    {(node.indexes?.length || node.documents_read !== undefined) && (
                      <div className="text-muted-foreground text-xs">
                        {node.indexes?.length ? `Indexes: ${node.indexes.join(", ")}` : "No index"}
                        {node.documents_read !== undefined && ` · ${node.documents_read.toLocaleString()} documents read`}
                      </div>
                    )}
                  </div>
                </TableCell>
                <TableCell className="text-right font-mono text-xs">{node.estimated_rows?.toLocaleString() ?? ""}</TableCell>
                <TableCell className="text-right font-mono text-xs">
                  <span className="inline-flex items-center gap-1">
                    {misestimated(node) && (
                      <span title="Far from the estimate" className="text-amber-600 dark:text-amber-400">
                        <IconAlertTriangle className="size-3.5" aria-label="Far from the estimate" />
                      </span>
                    )}
                    {node.rows?.toLocaleString() ?? ""}
                  </span>
                </TableCell>
                <TableCell>
                  {node.millis !== undefined && (
                    <div className="flex items-center gap-2">
                      <div className="bg-muted h-1.5 flex-1 overflow-hidden rounded">
                        <div className="bg-primary h-full" style={{ width: `${total > 0 ? Math.min(100, (node.millis / total) * 100) : 0}%` }} />
                      </div>
                      <span className="w-16 shrink-0 text-right font-mono text-xs">{formatMs(node.millis)}</span>
                    </div>
                  )}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </div>
  )
}
