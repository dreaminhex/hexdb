import { useState } from "react"
import { IconCircleCheck, IconHistory, IconRestore } from "@tabler/icons-react"

import { ConfirmDialog } from "@/components/confirm-dialog"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { usePoll } from "@/hooks/use-poll"
import { api, type ConfigVersionSummary, type LatticeConfig } from "@/lib/api"
import { SETTINGS } from "@/lib/settings-catalog"
import { toast } from "@/lib/toast"

function when(ms: number | undefined): string {
  return ms ? new Date(ms).toLocaleString() : "-"
}

/** A setting's plain name (an older version may hold one that's gone). */
const name = (key: string) => <span title={key}>{SETTINGS[key]?.title ?? key}</span>

/** Whether each server has the newest settings. */
export function HexesCard({ config }: { config: LatticeConfig }) {
  return (
    <Card className="gap-2">
      <CardHeader>
        <CardTitle>Your servers</CardTitle>
        <CardDescription>Whether each server (hex) has the newest settings.</CardDescription>
      </CardHeader>
      <CardContent>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Hex</TableHead>
              <TableHead>Role</TableHead>
              <TableHead>Version</TableHead>
              <TableHead>State</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {config.hexes.map((h) => {
              const current = config.version === 0 || h.config.sha256 === config.sha256
              const lost = h.status !== "active"
              return (
                <TableRow key={h.id}>
                  <TableCell className="font-medium whitespace-normal sm:whitespace-nowrap">
                    {h.name} {h.is_self && <span className="text-muted-foreground text-xs">(this hex)</span>}
                  </TableCell>
                  <TableCell>{h.role}</TableCell>
                  <TableCell className="tabular-nums">{h.config.version}</TableCell>
                  <TableCell>
                    {lost ? (
                      <Badge variant="outline">{h.status}</Badge>
                    ) : h.config.state === "rejected" ? (
                      <Badge variant="destructive" title={h.config.error ?? undefined}>
                        rejected version {h.config.rejected_version}
                      </Badge>
                    ) : current ? (
                      <Badge variant="outline" className="text-status-good gap-1">
                        <IconCircleCheck className="size-3" /> {h.config.state}
                      </Badge>
                    ) : (
                      <Badge variant="secondary">behind</Badge>
                    )}
                  </TableCell>
                </TableRow>
              )
            })}
          </TableBody>
        </Table>
      </CardContent>
    </Card>
  )
}

/** Every change to the shared settings, with a way back. */
export function HistoryCard({ refreshKey, onRolledBack, readOnly }: { refreshKey: number; onRolledBack: () => void; readOnly: boolean }) {
  const history = usePoll(() => api.configHistory(50), 0, [refreshKey])
  const [target, setTarget] = useState<ConfigVersionSummary | null>(null)
  const newest = history.data?.versions[0]?.version
  return (
    <Card className="gap-2">
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <IconHistory className="size-4" /> Changes
        </CardTitle>
        <CardDescription>Every change to the shared settings. Going back to an earlier version saves it as a new one, so nothing is lost.</CardDescription>
      </CardHeader>
      <CardContent>
        {history.error && <p className="text-destructive text-sm">{history.error.message}</p>}
        {history.data?.versions.length === 0 && <p className="text-muted-foreground text-sm">No changes yet; defaults apply.</p>}
        {history.data && history.data.versions.length > 0 && (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead className="hidden w-16 sm:table-cell">Version</TableHead>
                <TableHead>Saved</TableHead>
                <TableHead>Changes</TableHead>
                <TableHead className="w-24" />
              </TableRow>
            </TableHeader>
            <TableBody>
              {history.data.versions.map((v) => (
                <TableRow key={v.version}>
                  <TableCell className="hidden tabular-nums sm:table-cell">{v.version}</TableCell>
                  <TableCell className="text-xs whitespace-normal">
                    {v.valid ? (
                      <>
                        {when(v.time)} by {v.author}
                        {v.rollback_of ? <span className="text-muted-foreground"> · rollback to {v.rollback_of}</span> : null}
                        {v.comment ? <div className="text-muted-foreground">{v.comment}</div> : null}
                      </>
                    ) : (
                      <span className="text-destructive">Failed verification: {v.problem}</span>
                    )}
                  </TableCell>
                  <TableCell className="text-xs whitespace-normal">
                    {v.diff?.changed.map((k) => <div key={`c${k}`}>{name(k)}</div>)}
                    {v.diff?.removed.map((k) => <div key={`r${k}`}>{name(k)}, back to the default</div>)}
                  </TableCell>
                  <TableCell>
                    {v.valid && v.version !== newest && !readOnly && (
                      <Button variant="outline" size="sm" onClick={() => setTarget(v)}>
                        <IconRestore /> Roll back
                      </Button>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
      <ConfirmDialog
        open={target !== null}
        onOpenChange={(open) => !open && setTarget(null)}
        title={`Roll back to version ${target?.version}?`}
        description="Its settings and secrets are saved as a new version and sent to every hex. Later versions stay in the history."
        confirmLabel="Roll back"
        onConfirm={async () => {
          if (!target) return
          const result = await api.rollbackConfig(target.version, `Rolled back to version ${target.version}`)
          toast.success(`Saved as version ${result.version}.`)
          onRolledBack()
        }}
      />
    </Card>
  )
}
