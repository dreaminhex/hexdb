import { IconLoader2, IconRefresh } from "@tabler/icons-react"

import { HowItWorks } from "@/components/how-it-works"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { usePoll } from "@/hooks/use-poll"
import { api, type QueryShape } from "@/lib/api"

function ms(value: number): string {
  return value < 10 ? `${value.toFixed(2)} ms` : `${Math.round(value).toLocaleString()} ms`
}

/** Documents read per match: high means the query reads much more than it returns. */
function readsPerMatch(shape: QueryShape): number | null {
  if (shape.avg_returned <= 0) return shape.avg_scanned > 0 ? Infinity : null
  return shape.avg_scanned / shape.avg_returned
}

/**
 * The query shapes that cost this hex the most time, across the tessellations the user manages:
 * the filter and sort fields without their values, how often each ran, and how long it took.
 */
export function QueryPerformancePage() {
  const shapes = usePoll(() => api.queryShapes(100), 0, [])
  const list = shapes.data?.shapes ?? []
  const total = list.reduce((sum, s) => sum + s.total_millis, 0)
  return (
    <div className="flex flex-1 flex-col gap-4 p-4 lg:p-6">
      <HowItWorks>
        Every query is recorded by its shape: the fields it filters and sorts on, without the values. The costliest shapes are first. A shape that
        reads many documents per match usually wants an index (the Tessellations page suggests them); to see where a single statement spends its
        time, use Explain under Run a query.
      </HowItWorks>
      <Card>
        <CardHeader className="flex flex-row items-start justify-between gap-4">
          <div>
            <CardTitle>Costliest query shapes</CardTitle>
            <CardDescription>
              On this hex{shapes.data ? ` (${shapes.data.hex})` : ""}, kept for 30 days. Each hex records the queries it answers.
            </CardDescription>
          </div>
          <Button variant="outline" size="sm" onClick={() => shapes.refresh()} disabled={shapes.loading}>
            {shapes.loading ? <IconLoader2 className="animate-spin" /> : <IconRefresh />}
            Refresh
          </Button>
        </CardHeader>
        <CardContent className="px-0">
          {shapes.error && <p className="text-destructive px-6 text-sm">{shapes.error.message}</p>}
          {shapes.data && list.length === 0 && <p className="text-muted-foreground px-6 text-sm">No queries recorded yet.</p>}
          {list.length > 0 && (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Tessellation</TableHead>
                  <TableHead>Shape</TableHead>
                  <TableHead className="text-right">Runs</TableHead>
                  <TableHead className="text-right">Share of time</TableHead>
                  <TableHead className="text-right">Average</TableHead>
                  <TableHead className="text-right">Slowest</TableHead>
                  <TableHead className="text-right">Read per match</TableHead>
                  <TableHead>Indexes</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {list.map((shape) => {
                  const ratio = readsPerMatch(shape)
                  return (
                    <TableRow key={`${shape.tessellation}:${shape.description}`}>
                      <TableCell className="font-mono text-xs">{shape.tessellation}</TableCell>
                      <TableCell className="max-w-[22rem] whitespace-normal text-sm">{shape.description}</TableCell>
                      <TableCell className="text-right font-mono text-xs">{shape.count.toLocaleString()}</TableCell>
                      <TableCell className="text-right font-mono text-xs">{total > 0 ? `${Math.round((shape.total_millis / total) * 100)}%` : ""}</TableCell>
                      <TableCell className="text-right font-mono text-xs">{ms(shape.avg_millis)}</TableCell>
                      <TableCell className="text-right font-mono text-xs">{ms(shape.max_millis)}</TableCell>
                      <TableCell className="text-right font-mono text-xs">
                        {ratio === null ? (
                          ""
                        ) : ratio >= 10 ? (
                          <Badge variant="outline" className="border-amber-500/50 font-mono text-amber-700 dark:text-amber-400" title="Reads many documents per match">
                            {Number.isFinite(ratio) ? `${Math.round(ratio).toLocaleString()}×` : "no matches"}
                          </Badge>
                        ) : (
                          `${ratio.toFixed(1)}×`
                        )}
                      </TableCell>
                      <TableCell className="text-muted-foreground font-mono text-xs">{shape.indexes.length ? shape.indexes.join(", ") : "none"}</TableCell>
                    </TableRow>
                  )
                })}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>
    </div>
  )
}
