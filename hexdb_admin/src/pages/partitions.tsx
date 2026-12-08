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
  const cutAge = p.last_cut_ms ? Math.max(0, Math.round((Date.now() - p.last_cut_ms) / 1000)) : null

  return (
    <div className="flex flex-col gap-4">
      <Card>
        <CardHeader>
          <CardTitle>Partitions</CardTitle>
          <CardDescription>
            {!p.enabled
              ? "Partitioning is off (partitioning.enabled)."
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
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Hexes waiting to form a partition</CardTitle>
          <CardDescription>
            {p.partitions.length === 1
              ? "Hexes started with partitioning.join_as. Until a partition is formed of them they hold no data and aren't elected."
              : "Hexes that joined the lattice but aren't in any partition: they hold no data and aren't elected until a partition is formed of them."}{" "}
            Hexes started with the same label are listed together. A partition needs three hexes to fail over by itself.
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
