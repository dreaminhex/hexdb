import { HowItWorks } from "@/components/how-it-works"
import { Badge } from "@/components/ui/badge"
import { Card } from "@/components/ui/card"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { usePoll } from "@/hooks/use-poll"
import { api, type PluginStatus } from "@/lib/api"
import { formatNumber } from "@/lib/format"
import { cn } from "@/lib/utils"

const STATE: Record<string, { label: string; dot: string; hint: string }> = {
  running: { label: "Running", dot: "bg-status-good", hint: "Receiving changes." },
  standby: { label: "Standby", dot: "bg-muted-foreground", hint: "Plugins run on the Overseer; this hex is a replica." },
  disabled: { label: "Disabled", dot: "bg-muted-foreground", hint: "Set \"enabled\": true in the registry to run it." },
  invalid: { label: "Invalid", dot: "bg-destructive", hint: "The manifest couldn't be loaded." },
  error: { label: "Restarting", dot: "bg-status-warning", hint: "It stopped and is restarted every 5 seconds." },
}

/** Plugins from the registry and their delivery state. */
export function PluginsPage() {
  const plugins = usePoll(api.plugins, 5_000)
  const rows = plugins.data?.plugins ?? []

  return (
    <div className="flex flex-1 flex-col gap-4 p-4 lg:p-6">
      <HowItWorks>
        Plugins run while this hex is the Overseer. Stream plugins receive every committed change, in order (a process reads JSON lines on
        stdin; a webhook receives batched POSTs); log and metrics plugins receive this hex's logs and metrics; source plugins write into
        HexDB with their own API key.
        {plugins.data && (
          <>
            {" "}
            Registry: <span className="text-foreground font-mono text-xs">{plugins.data.registry}</span>
            {!plugins.data.enabled && " (loading plugins is off in Settings)"}.
          </>
        )}
      </HowItWorks>
      {plugins.error && <p className="text-destructive text-sm">{plugins.error.message}</p>}
      <Card className="gap-0 overflow-hidden py-0">
        <Table>
          <TableHeader className="bg-muted/60">
            <TableRow>
              <TableHead className="pl-4 sm:pl-6">Plugin</TableHead>
              <TableHead className="hidden sm:table-cell">Runtime / type</TableHead>
              <TableHead>State</TableHead>
              <TableHead className="pr-4 text-right md:pr-2">Delivered</TableHead>
              <TableHead className="hidden text-right md:table-cell">Last seq</TableHead>
              <TableHead className="hidden pr-6 text-right md:table-cell">Restarts</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((p) => (
              <PluginRow key={p.id} plugin={p} />
            ))}
            {plugins.data && rows.length === 0 && (
              <TableRow>
                <TableCell colSpan={6} className="text-muted-foreground py-10 text-center">
                  No plugins in the registry.
                </TableCell>
              </TableRow>
            )}
          </TableBody>
        </Table>
      </Card>
    </div>
  )
}

function PluginRow({ plugin: p }: { plugin: PluginStatus }) {
  const state = STATE[p.state] ?? { label: p.state, dot: "bg-muted-foreground", hint: "" }
  return (
    <TableRow className="align-top">
      <TableCell className="pl-4 whitespace-normal sm:pl-6 sm:whitespace-nowrap">
        <div className="font-medium">
          {p.name} {p.version && <span className="text-muted-foreground text-xs font-normal">v{p.version}</span>}
        </div>
        <div className="text-muted-foreground font-mono text-xs">{p.id}</div>
        {p.description && <div className="text-muted-foreground mt-1 max-w-xl text-xs whitespace-normal">{p.description}</div>}
        {p.last_error && <div className="text-destructive mt-1 max-w-xl text-xs whitespace-normal">{p.last_error}</div>}
      </TableCell>
      <TableCell className="hidden sm:table-cell">
        {p.runtime ? <Badge variant="outline">{p.runtime}</Badge> : <span className="text-muted-foreground">—</span>}
        {p.runtime === "process" && (
          <div
            className={cn("mt-1 text-xs", p.sandboxed ? "text-muted-foreground" : "text-amber-600 dark:text-amber-500")}
            title={p.sandboxed ? "Runs in the sandbox, with only what its plugin.toml declares" : "Runs with the server's privileges (\"sandbox\": false in the registry)"}
          >
            {p.sandboxed ? "sandboxed" : "not sandboxed"}
          </div>
        )}
        {p.type && <div className="text-muted-foreground mt-1 text-xs">{p.type}</div>}
      </TableCell>
      <TableCell>
        <span className="flex items-center gap-2" title={state.hint}>
          <span className={cn("size-2 rounded-full", state.dot)} />
          {state.label}
        </span>
        {p.skipped > 0 && <div className="text-muted-foreground text-xs">{formatNumber(p.skipped)} skipped</div>}
      </TableCell>
      <TableCell className="pr-4 text-right tabular-nums md:pr-2">{formatNumber(p.delivered)}</TableCell>
      <TableCell className="hidden text-right tabular-nums md:table-cell">{p.last_seq ? formatNumber(p.last_seq) : "—"}</TableCell>
      <TableCell className="hidden pr-6 text-right tabular-nums md:table-cell">{formatNumber(p.restarts)}</TableCell>
    </TableRow>
  )
}
