import { IconCircleArrowUp, IconLoader2 } from "@tabler/icons-react"

import { Badge } from "@/components/ui/badge"
import type { Updates } from "@/lib/api"
import { cn } from "@/lib/utils"

/** A rolling update's progress, hex by hex. */
export function RolloutProgress({ rollout }: { rollout: NonNullable<Updates["rollout"]> }) {
  return (
    <div role="status" className={cn("rounded-lg border px-4 py-3 text-sm", rollout.state === "failed" ? "border-destructive/40 bg-destructive/10" : "bg-muted/50")}>
      <div className="flex flex-wrap items-center gap-2">
        {rollout.state === "running" ? <IconLoader2 className="size-4 animate-spin" aria-hidden /> : <IconCircleArrowUp className="size-4" aria-hidden />}
        <span className="font-medium">
          {rollout.state === "running" && `Updating the lattice to HexDB ${rollout.target}`}
          {rollout.state === "done" && `The lattice is updated to HexDB ${rollout.target}`}
          {rollout.state === "failed" && `The update to HexDB ${rollout.target} stopped`}
        </span>
        <span className="text-muted-foreground text-xs">started by {rollout.started_by}</span>
      </div>
      {rollout.error && <p className="mt-1 text-xs">{rollout.error}. The hexes not yet updated keep running their version.</p>}
      <ol className="mt-2 flex flex-wrap gap-2">
        {rollout.steps.map((s) => (
          <li key={s.id}>
            <Badge variant={s.state === "done" ? "default" : s.state === "failed" ? "destructive" : "outline"} className="gap-1 font-normal">
              {(s.state === "updating" || s.state === "handing over") && <IconLoader2 className="size-3 animate-spin" aria-hidden />}
              {s.hex}: {s.state}
            </Badge>
          </li>
        ))}
      </ol>
      {rollout.steps
        .filter((s) => s.state === "waiting for an operator" && s.command)
        .map((s) => (
          <p key={s.id} className="mt-2 text-xs">
            <span className="font-medium">{s.hex}</span> needs an operator to run: <code className="bg-muted rounded px-1">{s.command}</code>
          </p>
        ))}
    </div>
  )
}
