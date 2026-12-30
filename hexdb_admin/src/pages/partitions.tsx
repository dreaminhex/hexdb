import { useState } from "react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { usePoll } from "@/hooks/use-poll"
import { api, errorMessage, type PartitionCandidate } from "@/lib/api"
import { toast } from "@/lib/toast"

/** Candidates grouped by their `partitioning.join_as` label (unlabelled last). */
function byLabel(candidates: PartitionCandidate[]): [string, PartitionCandidate[]][] {
  const groups = new Map<string, PartitionCandidate[]>()
  for (const c of candidates) groups.set(c.join_as, [...(groups.get(c.join_as) ?? []), c])
  return [...groups.entries()].sort(([a], [b]) => (a === "" ? 1 : b === "" ? -1 : a.localeCompare(b)))
}

/**
 * Partitions (administrators): which partition owns how many of the 64 slices and which hexes
 * serve it, and the hexes waiting to form a new partition, grouped by their label.
 */
export function PartitionsPage() {
  const state = usePoll(() => api.partitions(), 10_000, [])
  // The label group being formed into a partition, and the administrator's password for it.
  const [forming, setForming] = useState<string | null>(null)
  const [password, setPassword] = useState("")
  const [busy, setBusy] = useState(false)
  // An action on slices waiting for the administrator's password (see `Confirm`).
  const [confirm, setConfirm] = useState<{ what: string; run: (password: string) => Promise<unknown>; done: string } | null>(null)
  const p = state.data
  if (!p) return null
  const name = (id: string) => p.names[id] ?? id
  const groups = byLabel(p.candidates)
  const form = async (hexes: PartitionCandidate[]) => {
    setBusy(true)
    try {
      const next = await api.formPartition(
        hexes.map((h) => h.id),
        password,
      )
      const formed = next.partitions[next.partitions.length - 1]
      toast.success(`Partition ${formed?.id ?? ""} formed of ${hexes.length} hex${hexes.length === 1 ? "" : "es"}. It holds no slices until some move to it.`)
      setForming(null)
      setPassword("")
      state.refresh()
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }
  const confirmed = async () => {
    if (!confirm) return
    setBusy(true)
    try {
      await confirm.run(password)
      toast.success(confirm.done)
      setConfirm(null)
      setPassword("")
      state.refresh()
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }
  const ask = (what: string, done: string, run: (password: string) => Promise<unknown>) => {
    setForming(null)
    setPassword("")
    setConfirm({ what, done, run })
  }
  const draining = p.rebalancing?.draining ?? []
  const moveLabel = (state: string) => ({ copying: "copying", fenced: "catching up (writes held)", flipped: "moved, old copy being deleted", done: "done", aborting: "being undone", aborted: "undone" })[state] ?? state
  const cutAge = p.last_cut_ms ? Math.max(0, Math.round((Date.now() - p.last_cut_ms) / 1000)) : null

  return (
    <div className="flex flex-1 flex-col gap-4 p-4 lg:p-6">
      {confirm && (
        <form
          className="flex flex-col gap-2 rounded-md border p-3 text-sm"
          onSubmit={(e) => {
            e.preventDefault()
            void confirmed()
          }}
        >
          <p>{confirm.what} This changes where the lattice&apos;s data lives, so enter your password again.</p>
          <div className="flex items-center gap-2">
            <Input type="password" autoComplete="current-password" placeholder="Password" value={password} onChange={(e) => setPassword(e.target.value)} required className="max-w-xs" />
            <Button type="submit" size="sm" disabled={busy || !password}>
              Confirm
            </Button>
            <Button type="button" size="sm" variant="ghost" onClick={() => setConfirm(null)}>
              Cancel
            </Button>
          </div>
        </form>
      )}
      <Card>
        <CardHeader>
          <CardTitle>Partitions</CardTitle>
          <CardDescription>
            {!p.enabled
              ? "Your data isn't split: every server holds all of it. Splitting is for data too big for one server, and is turned on in the config file (partitioning.enabled)."
              : p.partitions.length === 1
                ? "This lattice is one partition: every hex holds every slice."
                : `Map epoch ${p.epoch}. Each partition owns some of the 64 slices and has its own Overseer.${cutAge !== null ? ` Last cut ${cutAge} s ago.` : ""}`}
          </CardDescription>
        </CardHeader>
        <CardContent>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Partition</TableHead>
                <TableHead>Slices</TableHead>
                <TableHead>Hexes</TableHead>
                <TableHead />
              </TableRow>
            </TableHeader>
            <TableBody>
              {p.partitions.map((part) => (
                <TableRow key={part.id}>
                  <TableCell>
                    {part.id}
                    {p.this_hex === part.id && (
                      <Badge variant="outline" className="ml-2">
                        this hex
                      </Badge>
                    )}
                  </TableCell>
                  <TableCell>{part.slices.length}</TableCell>
                  <TableCell>{part.hexes.length === 0 ? "every hex" : part.hexes.map(name).join(", ")}</TableCell>
                  <TableCell className="text-right">
                    {draining.includes(part.id) ? (
                      <Badge variant="outline">being removed</Badge>
                    ) : (
                      part.id !== 0 &&
                      p.enabled && (
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() =>
                            ask(
                              `Remove partition ${part.id}: its ${part.slices.length} slices move to the other partitions, one at a time, then its hexes wait to form a partition again.`,
                              `Partition ${part.id} is being removed.`,
                              (pw) => api.removePartition(part.id, pw),
                            )
                          }
                        >
                          Remove
                        </Button>
                      )
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </CardContent>
      </Card>

      {p.enabled && p.partitions.length > 1 && (
        <Card>
          <CardHeader>
            <CardTitle>Slice moves</CardTitle>
            <CardDescription>
              {p.rebalancing?.halted
                ? "This lattice was restored to a cut: no slice move goes on, not even one under way, until you resume rebalancing."
                : p.rebalancing?.paused
                ? "Rebalancing is paused: no new move starts by itself (removing a partition still moves its slices)."
                : "Rebalancing is on: the Overseer of partition 0 moves one slice at a time until every partition has about as many."}{" "}
              While a slice catches up at the end of its move, its writes are refused for a few seconds; send them again.
            </CardDescription>
          </CardHeader>
          <CardContent className="flex flex-col gap-3">
            <div>
              <Button
                size="sm"
                variant="outline"
                onClick={() =>
                  p.rebalancing?.paused
                    ? ask("Resume rebalancing.", "Rebalancing resumed.", (pw) => api.setRebalancing(false, pw))
                    : ask("Pause rebalancing: the move under way finishes, and no other starts.", "Rebalancing paused.", (pw) => api.setRebalancing(true, pw))
                }
              >
                {p.rebalancing?.paused ? "Resume rebalancing" : "Pause rebalancing"}
              </Button>
            </div>
            {p.moves.length === 0 ? (
              <p className="text-muted-foreground text-sm">No slice has moved yet.</p>
            ) : (
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Slice</TableHead>
                    <TableHead>From</TableHead>
                    <TableHead>To</TableHead>
                    <TableHead>State</TableHead>
                    <TableHead>Started</TableHead>
                    <TableHead />
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {p.moves.map((m) => (
                    <TableRow key={m.id}>
                      <TableCell>{m.slice}</TableCell>
                      <TableCell>{m.from}</TableCell>
                      <TableCell>{m.to}</TableCell>
                      <TableCell>
                        {moveLabel(m.state)}
                        {m.error && <span className="text-muted-foreground block text-xs">{m.error}</span>}
                      </TableCell>
                      <TableCell>{new Date(m.started_ms).toLocaleString()}</TableCell>
                      <TableCell className="text-right">
                        {(m.state === "copying" || m.state === "fenced") && !m.abort_requested && (
                          <Button size="sm" variant="ghost" onClick={() => ask(`Stop moving slice ${m.slice}: it stays in partition ${m.from}.`, "The move is being undone.", (pw) => api.abortSliceMove(pw))}>
                            Stop
                          </Button>
                        )}
                        {m.state === "done" && (
                          <Button
                            size="sm"
                            variant="ghost"
                            onClick={() =>
                              ask(`Undo: move slice ${m.slice} back to partition ${m.from}. Rebalancing pauses, so it isn't moved again.`, "The slice is moving back.", (pw) => api.undoSliceMove(m.id, pw))
                            }
                          >
                            Undo
                          </Button>
                        )}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </CardContent>
        </Card>
      )}

      <Card>
        <CardHeader>
          <CardTitle>Hexes waiting to form a partition</CardTitle>
          <CardDescription>
            {p.partitions.length === 1
              ? "Hexes started with partitioning.join_as. Until a partition is formed of them they hold no data and aren't elected."
              : "Hexes that joined the lattice but aren't in any partition: they hold no data and aren't elected until a partition is formed of them."}{" "}
            Hexes started with the same label are listed together. A partition needs three hexes to fail over by itself. Once formed, slices move to it by
            themselves unless rebalancing is paused.
          </CardDescription>
        </CardHeader>
        <CardContent className="flex flex-col gap-4">
          {groups.length === 0 && <p className="text-muted-foreground text-sm">None.</p>}
          {groups.map(([label, hexes]) => (
            <div key={label} className="flex flex-col gap-2">
              <div className="flex items-center gap-2 text-sm font-medium">
                {label === "" ? "No label" : `Label "${label}"`}
                <Badge variant="outline">
                  {hexes.length} hex{hexes.length === 1 ? "" : "es"}
                </Badge>
                {p.enabled && forming !== label && (
                  <Button
                    size="sm"
                    variant="outline"
                    className="ml-auto"
                    onClick={() => {
                      setConfirm(null)
                      setForming(label)
                      setPassword("")
                    }}
                  >
                    Form partition
                  </Button>
                )}
              </div>
              {forming === label && (
                <form
                  className="flex flex-col gap-2 rounded-md border p-3 text-sm"
                  onSubmit={(e) => {
                    e.preventDefault()
                    void form(hexes)
                  }}
                >
                  <p>
                    Form a new partition of {hexes.map((h) => h.name).join(", ")}. It starts with no slices; this changes where the lattice&apos;s writes can go, so enter
                    your password again.
                  </p>
                  {hexes.length < 3 && (
                    <p className="text-amber-600 dark:text-amber-400">
                      With {hexes.length} hex{hexes.length === 1 ? "" : "es"} the partition can&apos;t fail over by itself: if {hexes.length === 1 ? "it stops" : "one stops"}, its slices
                      can&apos;t be written until it&apos;s back.
                    </p>
                  )}
                  <div className="flex items-center gap-2">
                    <Input type="password" autoComplete="current-password" placeholder="Password" value={password} onChange={(e) => setPassword(e.target.value)} required className="max-w-xs" />
                    <Button type="submit" size="sm" disabled={busy || !password}>
                      Form partition
                    </Button>
                    <Button type="button" size="sm" variant="ghost" onClick={() => setForming(null)}>
                      Cancel
                    </Button>
                  </div>
                </form>
              )}
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Hex</TableHead>
                    <TableHead>Region</TableHead>
                    <TableHead>Version</TableHead>
                    <TableHead>Memory</TableHead>
                    <TableHead>Disk</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {hexes.map((h) => (
                    <TableRow key={h.id}>
                      <TableCell>{h.name}</TableCell>
                      <TableCell>{h.region || "—"}</TableCell>
                      <TableCell>{h.version}</TableCell>
                      <TableCell>{h.ram_mb} MB</TableCell>
                      <TableCell>{h.disk_mb} MB</TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </div>
          ))}
        </CardContent>
      </Card>
    </div>
  )
}
