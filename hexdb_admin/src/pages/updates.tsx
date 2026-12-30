import { useState } from "react"
import { IconCircleArrowUp, IconExternalLink, IconLoader2 } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { HowItWorks } from "@/components/how-it-works"
import { ConfirmDialog } from "@/components/confirm-dialog"
import { RolloutProgress } from "@/components/rollout-progress"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { usePoll } from "@/hooks/use-poll"
import { api, type Updates } from "@/lib/api"
import { isNewer } from "@/lib/version"

type Step = NonNullable<Updates["plan"]>[number]

const HOW: Record<Step["method"], string> = {
  hosted: "By the hosting service",
  fly: "On Fly.io, through the Machines API",
  binary: "Replaces its own binaries and restarts",
  manual: "Needs an operator",
}

/**
 * Updates for every lattice (administrators): the release this lattice could move to, how each hex
 * would be moved, and the rolling update, one hex at a time with the Overseer last.
 */
export function UpdatesPage() {
  const updates = usePoll(() => api.updates(), 5000, [])
  const [confirming, setConfirming] = useState(false)
  const data = updates.data
  const release = data?.release
  const offer = data?.target ?? (data?.offer && "version" in data.offer ? data.offer.version : null)
  const plan = data?.plan ?? []
  const behind = plan.filter((p) => p.needs_update)
  const manual = behind.filter((p) => p.method === "manual")
  const running = data?.rollout?.state === "running"
  const canRoll = !!offer && behind.length > 0 && !running

  return (
    <div className="flex flex-1 flex-col gap-4 p-4 lg:p-6">
      <HowItWorks>
        Each hex checks for a new release a minute after it starts and then daily, and administrators are emailed once per release. Pressing Update
        moves the hexes one at a time: the next waits until the last is back and caught up, and the Overseer goes last, after handing its role to an
        updated hex. A release marked as an emergency starts on its own 30 minutes after the email. Every step is in the audit trail.
      </HowItWorks>
      {updates.error && <p className="text-destructive text-sm">{updates.error.message}</p>}
      {!data && !updates.error && <IconLoader2 className="text-muted-foreground size-5 animate-spin" aria-label="Loading" />}
      {data && (
        <>
          {data.rollout && <RolloutProgress rollout={data.rollout} />}
          <Card>
            <CardHeader>
              <CardTitle className="flex flex-wrap items-center gap-2">
                This hex runs HexDB {data.running}
                {offer && isNewer(offer, data.running) && <Badge>HexDB {offer} is available</Badge>}
              </CardTitle>
              <CardDescription>
                {!release?.enabled && "This server doesn't look for new releases, because its config file turns that off (updates.check). "}
                {release?.error && `The last check failed: ${release.error}. `}
                {release?.checked && `Last checked ${new Date(release.checked).toLocaleString()}. `}
                {release?.latest && `The newest release is ${release.latest}.`}
              </CardDescription>
            </CardHeader>
            <CardContent className="flex flex-wrap items-center gap-3">
              <Button size="sm" disabled={!canRoll} onClick={() => setConfirming(true)}>
                <IconCircleArrowUp /> {offer && behind.length > 0 ? `Update to ${offer}` : release?.enabled ? "Up to date" : "No update found"}
              </Button>
              {release?.url && (
                <a href={release.url} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1 text-xs font-medium underline underline-offset-4">
                  Release notes <IconExternalLink className="size-3.5" aria-hidden />
                </a>
              )}
            </CardContent>
          </Card>
          {plan.length > 0 ? (
            <Card className="p-0">
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Hex</TableHead>
                    <TableHead>Version</TableHead>
                    <TableHead>Runs as</TableHead>
                    <TableHead>How it's updated</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {plan.map((p) => (
                    <TableRow key={p.hex}>
                      <TableCell className="font-medium">{p.hex}</TableCell>
                      <TableCell>
                        {p.version} {p.needs_update && <Badge variant="outline">behind</Badge>}
                      </TableCell>
                      <TableCell className="text-muted-foreground text-xs">{p.runs_as}</TableCell>
                      <TableCell className="text-xs">
                        {HOW[p.method]}
                        {p.command && <code className="bg-muted mt-1 block w-fit rounded px-1">{p.command}</code>}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </Card>
          ) : (
            <p className="text-muted-foreground text-sm">{offer ? "Every hex runs the newest release." : "No newer release has been found yet."}</p>
          )}
        </>
      )}
      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        title={`Update the lattice to HexDB ${offer}?`}
        description={
          <>
            Each hex is updated in turn, and the next waits until it's back and caught up. The Overseer goes last: it hands its role to an updated hex
            first, so writes pause for a few seconds, once. Reads keep working throughout. It takes a few minutes per hex.
            {manual.length > 0 && (
              <span className="mt-2 block text-xs">
                {manual.map((p) => p.hex).join(", ")} {manual.length === 1 ? "needs" : "need"} an operator: the rollout waits up to a day at each, until
                it's back on the new release, and shows its command while it waits.
              </span>
            )}
          </>
        }
        confirmLabel="Update"
        onConfirm={async () => {
          await api.startRollout()
          toast.success(`Updating the lattice to HexDB ${offer}.`)
          await updates.refresh()
        }}
      />
    </div>
  )
}
