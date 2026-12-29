import { useState } from "react"
import { IconAlertTriangle, IconEye, IconPlayerPause, IconPlayerPlay, IconPlugConnected, IconPlus, IconRefresh, IconSend, IconTrash } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { ConfirmDialog } from "@/components/confirm-dialog"
import { McpServersCard } from "@/components/mcp-servers"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Checkbox } from "@/components/ui/checkbox"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Textarea } from "@/components/ui/textarea"
import { usePoll } from "@/hooks/use-poll"
import {
  api,
  errorMessage,
  type ConnectionGrants,
  type DeliveryAttempt,
  type DeliveryState,
  type DeliverySummary,
  type ImportJob,
  type ImportPreview,
  type ImportStatus,
  type IntegrationConnection,
  type NotificationRule,
  type RulePreview,
} from "@/lib/api"
import { useAuth } from "@/lib/auth"
import { formatLagMs, formatNumber } from "@/lib/format"

const when = (ms: number | null | undefined) => (ms ? new Date(ms).toLocaleString() : "never")
const list = (text: string) =>
  text
    .split(/[\s,]+/)
    .map((s) => s.trim())
    .filter(Boolean)

const STATE_LABELS: Record<DeliveryState, string> = {
  pending: "Queued",
  retry: "Retrying",
  sending: "Sending",
  paused: "Paused",
  outcome_unknown: "Outcome unknown",
  dead_letter: "Dead letter",
  delivered: "Delivered",
  skipped: "Skipped",
  discarded: "Discarded",
}

function StateBadge({ state }: { state: DeliveryState }) {
  const variant =
    state === "dead_letter" || state === "outcome_unknown" ? "destructive" : state === "delivered" ? "default" : state === "paused" || state === "retry" ? "secondary" : "outline"
  return <Badge variant={variant}>{STATE_LABELS[state] ?? state}</Badge>
}

/** One field, labelled. */
function Field({ id, label, children, hint }: { id: string; label: string; children: React.ReactNode; hint?: string }) {
  return (
    <div className="grid gap-1.5">
      <Label htmlFor={id}>{label}</Label>
      {children}
      {hint && <p className="text-muted-foreground text-xs">{hint}</p>}
    </div>
  )
}

// ---------------------------------------------------------------------------
// Delivery health and the deliveries themselves
// ---------------------------------------------------------------------------

function AttemptsDialog({ partition, delivery, onOpenChange }: { partition: number; delivery: DeliverySummary | null; onOpenChange: (open: boolean) => void }) {
  const attempts = usePoll(() => (delivery ? api.deliveryAttempts(partition, delivery.id) : Promise.resolve({ attempts: [] as DeliveryAttempt[], next: null })), 0, [delivery?.id])
  return (
    <Dialog open={!!delivery} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <DialogTitle>Attempts</DialogTitle>
          <DialogDescription>Each call to the provider, with its outcome. Message contents and credentials are never kept.</DialogDescription>
        </DialogHeader>
        <div className="grid gap-2 text-sm">
          {(attempts.data?.attempts ?? []).length === 0 && <p className="text-muted-foreground">No attempts yet.</p>}
          {(attempts.data?.attempts ?? []).map((a) => (
            <div key={a.id} className="flex flex-wrap items-center justify-between gap-2 border-b pb-2">
              <span>
                #{a.attempt} · {when(a.at)} · {a.actor}
              </span>
              <span className="font-mono text-xs">
                {a.outcome.outcome}
                {a.outcome.error_code ? ` (${a.outcome.error_code})` : ""}
                {a.outcome.retry_after_ms ? `, retry in ${Math.round(a.outcome.retry_after_ms / 1000)}s` : ""}
              </span>
            </div>
          ))}
        </div>
      </DialogContent>
    </Dialog>
  )
}

function DeliveriesCard({ canAct, isAdmin }: { canAct: boolean; isAdmin: boolean }) {
  const partitions = usePoll(() => (isAdmin ? api.partitions().then((p) => p.partitions.map((x) => x.id)) : Promise.resolve([0])).catch(() => [0]), 0, [isAdmin])
  const [partition, setPartition] = useState(0)
  const [finished, setFinished] = useState(false)
  const page = usePoll(() => api.deliveries(partition, finished), 5000, [partition, finished])
  const [attempts, setAttempts] = useState<DeliverySummary | null>(null)
  const [replaying, setReplaying] = useState<DeliverySummary | null>(null)
  const [reconcile, setReconcile] = useState<"resume" | "mark_unknown" | "resume_capture" | null>(null)
  const status = page.data?.status

  const act = async (d: DeliverySummary, action: "pause" | "replay" | "discard") => {
    try {
      const next = await api.deliveryAction(partition, d.id, action)
      toast.success(`Delivery ${STATE_LABELS[next.state].toLowerCase()}.`)
      page.refresh()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  const counts = status?.by_state ?? {}
  return (
    <Card>
      <CardHeader>
        <CardTitle>Deliveries</CardTitle>
        <CardDescription>
          Notifications waiting for, or sent to, their provider. Each partition keeps its own; a send is recorded before the provider is called, so one that may have been posted is
          never resent on its own.
        </CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        <div className="flex flex-wrap items-center gap-3">
          <Label>Partition</Label>
          <Select value={String(partition)} onValueChange={(v) => setPartition(Number(v))}>
            <SelectTrigger className="w-28">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {(partitions.data ?? [0]).map((p) => (
                <SelectItem key={p} value={String(p)}>
                  {p}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          <label className="flex items-center gap-2 text-sm">
            <Checkbox checked={finished} onCheckedChange={(v) => setFinished(v === true)} /> Show finished
          </label>
          <Button variant="ghost" size="sm" onClick={() => page.refresh()}>
            <IconRefresh /> Refresh
          </Button>
        </div>
        {page.error && <p className="text-destructive text-sm">{errorMessage(page.error)}</p>}
        {status?.control.hold && (
          <div className="border-destructive/50 bg-destructive/5 grid gap-2 rounded-md border p-3 text-sm">
            <p className="flex items-center gap-2 font-medium">
              <IconAlertTriangle className="size-4" /> Delivery is held since {when(status.control.hold.since)}: {status.control.hold.reason}
            </p>
            <p className="text-muted-foreground">
              This data was restored, so the provider may already have some of these messages. Resume sends the restored work; marking it unknown stops anything that may have been
              sent before the backup until someone replays it.
            </p>
            {isAdmin && (
              <div className="flex gap-2">
                <Button size="sm" onClick={() => setReconcile("resume")}>
                  Resume restored work
                </Button>
                <Button size="sm" variant="outline" onClick={() => setReconcile("mark_unknown")}>
                  Mark possibly sent as unknown
                </Button>
              </div>
            )}
          </div>
        )}
        {status?.control.overflow && (
          <div className="border-destructive/50 bg-destructive/5 grid gap-2 rounded-md border p-3 text-sm">
            <p className="flex items-center gap-2 font-medium">
              <IconAlertTriangle className="size-4" /> Capture stopped at the backlog limit ({formatNumber(status.max_backlog)}) since {when(status.control.overflow.since)}:{" "}
              {formatNumber(status.control.overflow.missed)} events missed.
            </p>
            <p className="text-muted-foreground">Missed events are not captured later. Clear the backlog (fix the connection, discard what isn't needed), then resume capture.</p>
            {isAdmin && (
              <div>
                <Button size="sm" onClick={() => setReconcile("resume_capture")}>
                  Resume capture
                </Button>
              </div>
            )}
          </div>
        )}
        {status && (
          <div className="grid grid-cols-2 gap-3 text-sm sm:grid-cols-4 lg:grid-cols-7">
            {(
              [
                ["Captured, not queued", status.outbox],
                ["Queued", counts.pending ?? 0],
                ["Retrying", counts.retry ?? 0],
                ["Sending", counts.sending ?? 0],
                ["Paused", counts.paused ?? 0],
                ["Outcome unknown", counts.outcome_unknown ?? 0],
                ["Dead letters", counts.dead_letter ?? 0],
              ] as const
            ).map(([label, value]) => (
              <div key={label} className="rounded-md border p-2">
                <div className="text-muted-foreground text-xs">{label}</div>
                <div className={`text-lg font-semibold ${value > 0 && (label === "Outcome unknown" || label === "Dead letters") ? "text-destructive" : ""}`}>
                  {formatNumber(value)}
                </div>
              </div>
            ))}
          </div>
        )}
        {status && (
          <p className="text-muted-foreground text-xs">
            {formatNumber(status.active)} unfinished of {formatNumber(status.max_backlog)} allowed · {formatNumber(status.finished)} finished kept · watching{" "}
            {status.capturing.map((c) => c.tessellation).join(", ") || "nothing"} · adapters: {status.adapters.join(", ") || "none"}
          </p>
        )}
        <div className="grid gap-2">
          {(page.data?.deliveries ?? []).length === 0 && <p className="text-muted-foreground text-sm">{finished ? "No finished deliveries." : "Nothing waiting."}</p>}
          {(page.data?.deliveries ?? []).map((d) => (
            <div key={d.id} className="grid gap-1 rounded-md border p-3 text-sm">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-2">
                  <StateBadge state={d.state} />
                  <span className="font-medium">{d.rule_id}</span>
                  <span className="text-muted-foreground">
                    {d.source_tessellation} → {d.connection_id} / {d.destination}
                  </span>
                </div>
                <div className="flex flex-wrap gap-1">
                  <Button size="sm" variant="ghost" onClick={() => setAttempts(d)}>
                    Attempts ({d.attempts})
                  </Button>
                  {canAct && (d.state === "pending" || d.state === "retry") && (
                    <Button size="sm" variant="ghost" onClick={() => void act(d, "pause")}>
                      <IconPlayerPause /> Pause
                    </Button>
                  )}
                  {canAct && (d.state === "paused" || d.state === "dead_letter" || d.state === "outcome_unknown") && (
                    <Button size="sm" variant="ghost" onClick={() => (d.state === "outcome_unknown" ? setReplaying(d) : void act(d, "replay"))}>
                      <IconSend /> Replay
                    </Button>
                  )}
                  {canAct && !["sending", "delivered", "skipped", "discarded"].includes(d.state) && (
                    <Button size="sm" variant="ghost" onClick={() => void act(d, "discard")}>
                      <IconTrash /> Discard
                    </Button>
                  )}
                </div>
              </div>
              <div className="text-muted-foreground text-xs">
                Captured {when(d.event_created)} · last attempt {when(d.last_attempt_ms)}
                {d.last_error_code ? ` · ${d.last_error_code}` : ""}
                {d.next_attempt_ms && d.state === "retry" ? ` · next try ${when(d.next_attempt_ms)}` : ""}
              </div>
              {d.recovery && <p className="text-xs">{d.recovery}</p>}
            </div>
          ))}
        </div>
      </CardContent>
      <AttemptsDialog partition={partition} delivery={attempts} onOpenChange={(open) => !open && setAttempts(null)} />
      <ConfirmDialog
        open={!!replaying}
        onOpenChange={(open) => !open && setReplaying(null)}
        title="Replay a message that may already be posted?"
        description="The provider may have accepted this message before the connection dropped. Check the channel first: replaying can post it twice."
        confirmLabel="Replay, possibly twice"
        onConfirm={async () => {
          if (replaying) await api.deliveryAction(partition, replaying.id, "replay")
          toast.success("Replayed.")
          page.refresh()
        }}
      />
      <ConfirmDialog
        open={!!reconcile}
        onOpenChange={(open) => !open && setReconcile(null)}
        title={reconcile === "resume_capture" ? "Resume capture?" : "Release the restore hold?"}
        description={
          reconcile === "resume_capture"
            ? "Events missed while capture was stopped stay missed; new ones are captured again."
            : reconcile === "resume"
              ? "Restored deliveries are sent as they are, including any the provider may already have from before the backup."
              : "Sends that may have happened before the backup become outcome unknown and wait for a replay; the rest are sent."
        }
        confirmLabel={reconcile === "resume_capture" ? "Resume capture" : "Release hold"}
        onConfirm={async () => {
          if (reconcile === "resume_capture")
            await api.reconcileDelivery(partition, {
              action: "resume_capture",
              confirm: true,
            })
          else if (reconcile)
            await api.reconcileDelivery(partition, {
              action: "release_hold",
              restored: reconcile,
              confirm: true,
            })
          toast.success("Done.")
          page.refresh()
        }}
      />
    </Card>
  )
}

// ---------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------

function ConnectionDialog({
  open,
  onOpenChange,
  existing,
  onSaved,
}: {
  open: boolean
  onOpenChange: (o: boolean) => void
  existing: IntegrationConnection | null
  onSaved: () => void
}) {
  const users = usePoll(() => (open ? api.users() : Promise.resolve([])), 0, [open])
  const [form, setForm] = useState<IntegrationConnection>(
    () =>
      existing ?? {
        id: "",
        provider: "slack",
        account_id: "",
        name: "",
        owner: "",
        principal_user_id: "",
        destination_tessellations: [],
        allowed_destinations: [],
        enabled: true,
      },
  )
  const [credential, setCredential] = useState("")
  const [destinations, setDestinations] = useState((existing?.allowed_destinations ?? []).join(", "))
  const [tessellations, setTessellations] = useState((existing?.destination_tessellations ?? []).join(", "))
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const set = (patch: Partial<IntegrationConnection>) => setForm((f) => ({ ...f, ...patch }))
  const save = async () => {
    setBusy(true)
    setError(null)
    try {
      const body: IntegrationConnection = {
        ...form,
        allowed_destinations: list(destinations),
        destination_tessellations: list(tessellations),
        ...(credential ? { credential } : {}),
      }
      delete body.credential_ref
      if (existing) await api.updateIntegrationConnection(body)
      else await api.createIntegrationConnection(body)
      toast.success(existing ? (credential ? "Credential rotated." : "Connection saved.") : "Connection created.")
      onSaved()
      onOpenChange(false)
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }
  const people = (users.data ?? []).filter((u) => !u.is_locked)
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>{existing ? `Edit or reconnect ${existing.name}` : "New connection"}</DialogTitle>
          <DialogDescription>
            The credential is write-only: it's sealed when saved and never shown again. The connection user (not an administrator) is whose permissions apply to everything it sends
            or imports.
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          <div className="grid grid-cols-2 gap-3">
            <Field id="c-id" label="ID">
              <Input id="c-id" value={form.id} disabled={!!existing} onChange={(e) => set({ id: e.target.value })} placeholder="sales-slack" />
            </Field>
            <Field id="c-provider" label="Provider">
              <Select value={form.provider} disabled={!!existing} onValueChange={(v) => set({ provider: v as "slack" | "hubspot" })}>
                <SelectTrigger id="c-provider">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="slack">Slack (incoming webhook)</SelectItem>
                  <SelectItem value="hubspot">HubSpot (private app token)</SelectItem>
                </SelectContent>
              </Select>
            </Field>
          </div>
          <div className="grid grid-cols-2 gap-3">
            <Field id="c-name" label="Name">
              <Input id="c-name" value={form.name} onChange={(e) => set({ name: e.target.value })} />
            </Field>
            <Field id="c-account" label={form.provider === "slack" ? "Workspace" : "HubSpot account"}>
              <Input id="c-account" value={form.account_id} disabled={!!existing} onChange={(e) => set({ account_id: e.target.value })} />
            </Field>
          </div>
          <div className="grid grid-cols-2 gap-3">
            {(["owner", "principal_user_id"] as const).map((key) => (
              <Field key={key} id={`c-${key}`} label={key === "owner" ? "Owner" : "Connection user"}>
                {users.error ? (
                  <Input id={`c-${key}`} value={form[key]} onChange={(e) => set({ [key]: e.target.value })} placeholder="User ID" />
                ) : (
                  <Select value={form[key]} onValueChange={(v) => set({ [key]: v })}>
                    <SelectTrigger id={`c-${key}`}>
                      <SelectValue placeholder="Choose a user" />
                    </SelectTrigger>
                    <SelectContent>
                      {people.map((u) => (
                        <SelectItem key={u.id} value={u.id}>
                          {u.login}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                )}
              </Field>
            ))}
          </div>
          <Field
            id="c-credential"
            label={existing ? "New credential (leave empty to keep the current one)" : "Credential"}
            hint={
              form.provider === "slack" ? "https://hooks.slack.com/services/…, from a Slack app's Incoming Webhooks." : "A private app token with only crm.objects.contacts.read."
            }
          >
            <Input id="c-credential" type="password" autoComplete="off" value={credential} onChange={(e) => setCredential(e.target.value)} />
          </Field>
          {form.provider === "slack" ? (
            <Field id="c-destinations" label="Allowed destinations" hint="Names rules may send to, such as the channel's name. Comma separated.">
              <Input id="c-destinations" value={destinations} onChange={(e) => setDestinations(e.target.value)} placeholder="sales" />
            </Field>
          ) : (
            <Field id="c-tessellations" label="Import destinations" hint="Tessellations this connection's imports may write. Comma separated.">
              <Input id="c-tessellations" value={tessellations} onChange={(e) => setTessellations(e.target.value)} placeholder="crm_contacts" />
            </Field>
          )}
          {error && <p className="text-destructive text-sm">{error}</p>}
        </div>
        <DialogFooter>
          <Button variant="ghost" onClick={() => onOpenChange(false)}>
            Cancel
          </Button>
          <Button disabled={busy || !form.id || !form.name || !form.principal_user_id || (!existing && !credential)} onClick={() => void save()}>
            {existing ? "Save" : "Create connection"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function GrantsDialog({ connection, onOpenChange }: { connection: IntegrationConnection | null; onOpenChange: (o: boolean) => void }) {
  const grants = usePoll<ConnectionGrants | null>(() => (connection ? api.integrationConnectionGrants(connection.id) : Promise.resolve(null)), 0, [connection?.id])
  const g = grants.data
  return (
    <Dialog open={!!connection} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <DialogTitle>Effective grants: {connection?.name}</DialogTitle>
          <DialogDescription>
            What the connection user may do now, where the connection reads or writes. Row filters and field masks apply to everything it sends or imports.
          </DialogDescription>
        </DialogHeader>
        {grants.error && <p className="text-destructive text-sm">{errorMessage(grants.error)}</p>}
        {g && (
          <div className="grid gap-3 text-sm">
            <p>
              Connection user: <span className="font-medium">{g.principal?.login ?? "unavailable"}</span>
              {!g.available && <span className="text-destructive"> (unavailable: deleted, locked or an administrator)</span>}
            </p>
            {connection?.provider === "slack" && <p>Allowed destinations: {(g.allowed_destinations ?? []).join(", ") || "none"}</p>}
            <div className="grid gap-1">
              {g.tessellations.length === 0 && <p className="text-muted-foreground">No tessellations yet: add a rule or an import destination.</p>}
              {g.tessellations.map((t) => (
                <div key={t.tessellation} className="flex flex-wrap items-center gap-2 border-b pb-1">
                  <span className="font-medium">{t.tessellation}</span>
                  {t.import_destination && <Badge variant="outline">import destination</Badge>}
                  <Badge variant={t.read ? "secondary" : "destructive"}>{t.read ? "can read" : "can't read"}</Badge>
                  <Badge variant={t.write ? "secondary" : t.import_destination ? "destructive" : "outline"}>{t.write ? "can write" : "can't write"}</Badge>
                  {t.row_filter && <Badge variant="outline">row filter</Badge>}
                  {t.protected_fields && <Badge variant="outline">hidden or masked fields</Badge>}
                </div>
              ))}
            </div>
          </div>
        )}
      </DialogContent>
    </Dialog>
  )
}

function ConnectionsCard({ connections, reload, canAct, isAdmin }: { connections: IntegrationConnection[]; reload: () => void; canAct: boolean; isAdmin: boolean }) {
  const [editing, setEditing] = useState<IntegrationConnection | null | undefined>(undefined)
  const [grants, setGrants] = useState<IntegrationConnection | null>(null)
  const [pausing, setPausing] = useState<IntegrationConnection | null>(null)
  const [deleting, setDeleting] = useState<IntegrationConnection | null>(null)
  const [testing, setTesting] = useState<string | null>(null)
  const test = async (c: IntegrationConnection) => {
    setTesting(c.id)
    try {
      const result = await api.testIntegrationConnection(c.id)
      if (result.ok) toast.success(c.provider === "slack" ? "Slack accepted the test message." : "HubSpot answered with contacts.")
      else toast.error(`Test failed (${result.code}). ${result.recovery ?? ""}`)
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setTesting(null)
    }
  }
  const resume = async (c: IntegrationConnection) => {
    try {
      await api.updateIntegrationConnection({ ...c, enabled: true })
      toast.success("Resumed: waiting work is sent again.")
      reload()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }
  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-2">
        <div className="grid gap-1.5">
          <CardTitle>Connections</CardTitle>
          <CardDescription>Provider accounts, each with its own credential, connection user and grants.</CardDescription>
        </div>
        {isAdmin && (
          <Button size="sm" onClick={() => setEditing(null)}>
            <IconPlus /> New connection
          </Button>
        )}
      </CardHeader>
      <CardContent className="grid gap-2">
        {connections.length === 0 && <p className="text-muted-foreground text-sm">No connections yet.</p>}
        {connections.map((c) => (
          <div key={c.id} className="grid gap-1 rounded-md border p-3 text-sm">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-medium">{c.name}</span>
                <Badge variant="outline">{c.provider === "slack" ? "Slack" : "HubSpot"}</Badge>
                <Badge variant={c.enabled ? "secondary" : "destructive"}>{c.enabled ? "active" : "paused"}</Badge>
              </div>
              <div className="flex flex-wrap gap-1">
                <Button size="sm" variant="ghost" disabled={testing === c.id} onClick={() => void test(c)}>
                  <IconPlugConnected /> Test
                </Button>
                <Button size="sm" variant="ghost" onClick={() => setGrants(c)}>
                  <IconEye /> Grants
                </Button>
                {canAct &&
                  (c.enabled ? (
                    <Button size="sm" variant="ghost" onClick={() => setPausing(c)}>
                      <IconPlayerPause /> Pause
                    </Button>
                  ) : (
                    <Button size="sm" variant="ghost" onClick={() => void resume(c)}>
                      <IconPlayerPlay /> Resume
                    </Button>
                  ))}
                {isAdmin && (
                  <Button size="sm" variant="ghost" onClick={() => setEditing(c)}>
                    Edit / reconnect
                  </Button>
                )}
                {isAdmin && (
                  <Button size="sm" variant="ghost" onClick={() => setDeleting(c)}>
                    <IconTrash />
                  </Button>
                )}
              </div>
            </div>
            <div className="text-muted-foreground text-xs">
              {c.id} · account {c.account_id} · credential {c.credential_ref ?? "none"} · revision {c.revision}
              {c.provider === "slack" ? ` · destinations: ${c.allowed_destinations.join(", ") || "none"}` : ` · imports into: ${c.destination_tessellations.join(", ") || "none"}`}
            </div>
          </div>
        ))}
      </CardContent>
      {editing !== undefined && <ConnectionDialog open onOpenChange={(o) => !o && setEditing(undefined)} existing={editing} onSaved={reload} />}
      <GrantsDialog connection={grants} onOpenChange={(o) => !o && setGrants(null)} />
      <ConfirmDialog
        open={!!pausing}
        onOpenChange={(o) => !o && setPausing(null)}
        title={`Pause ${pausing?.name}?`}
        description="No new calls go to the provider. Queued deliveries and imports wait and continue on resume; a send already in flight finishes and records its outcome."
        confirmLabel="Pause"
        onConfirm={async () => {
          if (pausing)
            await api.updateIntegrationConnection({
              ...pausing,
              enabled: false,
            })
          toast.success("Paused.")
          reload()
        }}
      />
      <ConfirmDialog
        open={!!deleting}
        onOpenChange={(o) => !o && setDeleting(null)}
        title={`Delete ${deleting?.name}?`}
        description="Its credential is deleted. Rules and imports that use it stop."
        confirmLabel="Delete"
        confirmText={deleting?.id}
        onConfirm={async () => {
          if (deleting) await api.deleteIntegrationConnection(deleting.id)
          reload()
        }}
      />
    </Card>
  )
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

function RuleDialog({
  open,
  onOpenChange,
  existing,
  connections,
  onSaved,
}: {
  open: boolean
  onOpenChange: (o: boolean) => void
  existing: NotificationRule | null
  connections: IntegrationConnection[]
  onSaved: () => void
}) {
  const slack = connections.filter((c) => c.provider === "slack")
  const [form, setForm] = useState<NotificationRule>(
    () =>
      existing ?? {
        id: "",
        name: "",
        connection_id: slack[0]?.id ?? "",
        event: "document.created",
        tessellations: [],
        filter: {},
        fields: [],
        destination: "",
        link: true,
        enabled: true,
      },
  )
  const [tessellations, setTessellations] = useState(form.tessellations.join(", "))
  const [fields, setFields] = useState(form.fields.join(", "))
  const [filter, setFilter] = useState(JSON.stringify(form.filter ?? {}, null, 2))
  const [error, setError] = useState<string | null>(null)
  const set = (patch: Partial<NotificationRule>) => setForm((f) => ({ ...f, ...patch }))
  const connection = slack.find((c) => c.id === form.connection_id)
  const save = async () => {
    setError(null)
    let parsed: unknown
    try {
      parsed = JSON.parse(filter || "{}")
    } catch {
      setError("The filter isn't valid JSON.")
      return
    }
    try {
      const body = {
        ...form,
        tessellations: list(tessellations),
        fields: list(fields),
        filter: parsed,
      }
      if (existing) await api.updateNotificationRule(body)
      else await api.createNotificationRule(body)
      toast.success("Rule saved.")
      onSaved()
      onOpenChange(false)
    } catch (e) {
      setError(errorMessage(e))
    }
  }
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>{existing ? `Edit ${existing.name}` : "New Slack rule"}</DialogTitle>
          <DialogDescription>
            When a document is created in these tessellations and matches the filter, post the chosen fields. Updates, imports' backfills and documents that existed before never
            post.
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          <div className="grid grid-cols-2 gap-3">
            <Field id="r-id" label="ID">
              <Input id="r-id" value={form.id} disabled={!!existing} onChange={(e) => set({ id: e.target.value })} placeholder="new-customers" />
            </Field>
            <Field id="r-name" label="Name (the message's heading)">
              <Input id="r-name" value={form.name} onChange={(e) => set({ name: e.target.value })} />
            </Field>
          </div>
          <div className="grid grid-cols-2 gap-3">
            <Field id="r-connection" label="Connection">
              <Select value={form.connection_id} onValueChange={(v) => set({ connection_id: v, destination: "" })}>
                <SelectTrigger id="r-connection">
                  <SelectValue placeholder="A Slack connection" />
                </SelectTrigger>
                <SelectContent>
                  {slack.map((c) => (
                    <SelectItem key={c.id} value={c.id}>
                      {c.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            <Field id="r-destination" label="Destination">
              <Select value={form.destination} onValueChange={(v) => set({ destination: v })}>
                <SelectTrigger id="r-destination">
                  <SelectValue placeholder="An allowed destination" />
                </SelectTrigger>
                <SelectContent>
                  {(connection?.allowed_destinations ?? []).map((d) => (
                    <SelectItem key={d} value={d}>
                      {d}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
          </div>
          <Field id="r-tess" label="Tessellations" hint="Comma separated.">
            <Input id="r-tess" value={tessellations} onChange={(e) => setTessellations(e.target.value)} placeholder="crm_contacts" />
          </Field>
          <Field id="r-fields" label="Fields to send" hint="Only these reach Slack. A field the connection user sees masked or not at all stops the delivery instead.">
            <Input id="r-fields" value={fields} onChange={(e) => setFields(e.target.value)} placeholder="company" />
          </Field>
          <Field id="r-filter" label="Filter (JSON)">
            <Textarea id="r-filter" className="font-mono text-xs" rows={3} value={filter} onChange={(e) => setFilter(e.target.value)} />
          </Field>
          <label className="flex items-center gap-2 text-sm">
            <Checkbox checked={form.link} onCheckedChange={(v) => set({ link: v === true })} /> Add a link to the document (opening it needs a normal sign-in)
          </label>
          {error && <p className="text-destructive text-sm">{error}</p>}
        </div>
        <DialogFooter>
          <Button variant="ghost" onClick={() => onOpenChange(false)}>
            Cancel
          </Button>
          <Button disabled={!form.id || !form.name || !form.connection_id || !form.destination} onClick={() => void save()}>
            Save rule
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function RulePreviewDialog({ rule, onOpenChange }: { rule: NotificationRule | null; onOpenChange: (o: boolean) => void }) {
  const [documentId, setDocumentId] = useState("")
  const [preview, setPreview] = useState<RulePreview | null>(null)
  const [error, setError] = useState<string | null>(null)
  const run = async () => {
    setError(null)
    setPreview(null)
    try {
      setPreview(await api.previewNotificationRule(rule!.id, documentId.trim()))
    } catch (e) {
      setError(errorMessage(e))
    }
  }
  return (
    <Dialog open={!!rule} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <DialogTitle>Outbound message: {rule?.name}</DialogTitle>
          <DialogDescription>The exact message a document would send now, decided as the connection user. Nothing is sent.</DialogDescription>
        </DialogHeader>
        <div className="flex gap-2">
          <Input value={documentId} onChange={(e) => setDocumentId(e.target.value)} placeholder="Document ID" />
          <Button disabled={!documentId.trim()} onClick={() => void run()}>
            Preview
          </Button>
        </div>
        {error && <p className="text-destructive text-sm">{error}</p>}
        {preview?.decision === "send" && preview.message && (
          <div className="grid gap-2">
            <pre className="bg-muted overflow-auto rounded-md p-3 text-xs whitespace-pre-wrap">{preview.message.text}</pre>
            <details className="text-xs">
              <summary className="cursor-pointer">Request body</summary>
              <pre className="bg-muted mt-1 overflow-auto rounded-md p-3">{JSON.stringify(preview.message, null, 2)}</pre>
            </details>
          </div>
        )}
        {preview && preview.decision !== "send" && (
          <p className="text-sm">
            Nothing would be sent: {preview.decision.replace("_", " ")}
            {preview.code ? ` (${preview.code})` : ""}. {preview.reason}
          </p>
        )}
      </DialogContent>
    </Dialog>
  )
}

function RulesCard({ rules, connections, reload, isAdmin }: { rules: NotificationRule[]; connections: IntegrationConnection[]; reload: () => void; isAdmin: boolean }) {
  const [editing, setEditing] = useState<NotificationRule | null | undefined>(undefined)
  const [previewing, setPreviewing] = useState<NotificationRule | null>(null)
  const [deleting, setDeleting] = useState<NotificationRule | null>(null)
  const toggle = async (r: NotificationRule) => {
    try {
      await api.updateNotificationRule({ ...r, enabled: !r.enabled })
      toast.success(r.enabled ? "Rule paused: matching documents wait, nothing is sent." : "Rule resumed.")
      reload()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }
  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-2">
        <div className="grid gap-1.5">
          <CardTitle>Slack rules</CardTitle>
          <CardDescription>Which new documents post to Slack, and which of their fields.</CardDescription>
        </div>
        {isAdmin && (
          <Button size="sm" disabled={!connections.some((c) => c.provider === "slack")} onClick={() => setEditing(null)}>
            <IconPlus /> New rule
          </Button>
        )}
      </CardHeader>
      <CardContent className="grid gap-2">
        {rules.length === 0 && <p className="text-muted-foreground text-sm">No rules yet.</p>}
        {rules.map((r) => (
          <div key={r.id} className="grid gap-1 rounded-md border p-3 text-sm">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-medium">{r.name}</span>
                <Badge variant={r.enabled ? "secondary" : "destructive"}>{r.enabled ? "active" : "paused"}</Badge>
              </div>
              <div className="flex flex-wrap gap-1">
                <Button size="sm" variant="ghost" onClick={() => setPreviewing(r)}>
                  <IconEye /> Preview message
                </Button>
                {isAdmin && (
                  <>
                    <Button size="sm" variant="ghost" onClick={() => void toggle(r)}>
                      {r.enabled ? <IconPlayerPause /> : <IconPlayerPlay />} {r.enabled ? "Pause" : "Resume"}
                    </Button>
                    <Button size="sm" variant="ghost" onClick={() => setEditing(r)}>
                      Edit
                    </Button>
                    <Button size="sm" variant="ghost" onClick={() => setDeleting(r)}>
                      <IconTrash />
                    </Button>
                  </>
                )}
              </div>
            </div>
            <div className="text-muted-foreground text-xs">
              {r.tessellations.join(", ")} where {JSON.stringify(r.filter ?? {})} → {r.connection_id} / {r.destination} · fields: {r.fields.join(", ")}
              {r.link ? " · with link" : ""}
            </div>
          </div>
        ))}
      </CardContent>
      {editing !== undefined && <RuleDialog open onOpenChange={(o) => !o && setEditing(undefined)} existing={editing} connections={connections} onSaved={reload} />}
      <RulePreviewDialog rule={previewing} onOpenChange={(o) => !o && setPreviewing(null)} />
      <ConfirmDialog
        open={!!deleting}
        onOpenChange={(o) => !o && setDeleting(null)}
        title={`Delete ${deleting?.name}?`}
        description="Deliveries already queued for it are skipped."
        confirmLabel="Delete"
        onConfirm={async () => {
          if (deleting) await api.deleteNotificationRule(deleting.id)
          reload()
        }}
      />
    </Card>
  )
}

// ---------------------------------------------------------------------------
// Imports
// ---------------------------------------------------------------------------

function ImportDialog({
  open,
  onOpenChange,
  connections,
  onSaved,
}: {
  open: boolean
  onOpenChange: (o: boolean) => void
  connections: IntegrationConnection[]
  onSaved: () => void
}) {
  const hubspot = connections.filter((c) => c.provider === "hubspot")
  const [form, setForm] = useState<ImportJob>({
    id: "",
    name: "",
    source_connection_id: hubspot[0]?.id ?? "",
    fields: [],
    reconcile_hours: 24,
    destination_tessellation: "",
    schedule: "0 * * * *",
    enabled: true,
  })
  const [fields, setFields] = useState("email, firstname, lastname, company")
  const [rename, setRename] = useState("")
  const [error, setError] = useState<string | null>(null)
  const set = (patch: Partial<ImportJob>) => setForm((f) => ({ ...f, ...patch }))
  const connection = hubspot.find((c) => c.id === form.source_connection_id)
  const save = async () => {
    setError(null)
    const renames: Record<string, string> = {}
    for (const pair of list(rename)) {
      const [from, to] = pair.split("=")
      if (!from || !to) {
        setError("Renames look like email=contact_email.")
        return
      }
      renames[from] = to
    }
    try {
      await api.createImportJob({
        ...form,
        fields: list(fields),
        rename: renames,
      })
      toast.success("Import created; its backfill starts shortly.")
      onSaved()
      onOpenChange(false)
    } catch (e) {
      setError(errorMessage(e))
    }
  }
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>New HubSpot import</DialogTitle>
          <DialogDescription>
            Copies the chosen contact properties into a tessellation on a schedule. The first run backfills every contact without notifying any rule.
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          <div className="grid grid-cols-2 gap-3">
            <Field id="i-id" label="ID">
              <Input id="i-id" value={form.id} onChange={(e) => set({ id: e.target.value })} placeholder="contacts" />
            </Field>
            <Field id="i-name" label="Name">
              <Input id="i-name" value={form.name} onChange={(e) => set({ name: e.target.value })} />
            </Field>
          </div>
          <div className="grid grid-cols-2 gap-3">
            <Field id="i-connection" label="Connection">
              <Select value={form.source_connection_id} onValueChange={(v) => set({ source_connection_id: v, destination_tessellation: "" })}>
                <SelectTrigger id="i-connection">
                  <SelectValue placeholder="A HubSpot connection" />
                </SelectTrigger>
                <SelectContent>
                  {hubspot.map((c) => (
                    <SelectItem key={c.id} value={c.id}>
                      {c.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            <Field id="i-dest" label="Destination">
              <Select value={form.destination_tessellation} onValueChange={(v) => set({ destination_tessellation: v })}>
                <SelectTrigger id="i-dest">
                  <SelectValue placeholder="An import destination" />
                </SelectTrigger>
                <SelectContent>
                  {(connection?.destination_tessellations ?? []).map((t) => (
                    <SelectItem key={t} value={t}>
                      {t}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
          </div>
          <Field id="i-fields" label="Contact properties" hint="HubSpot property names. Only these are read and stored.">
            <Input id="i-fields" value={fields} onChange={(e) => setFields(e.target.value)} />
          </Field>
          <Field id="i-rename" label="Renames (optional)" hint="property=field, comma separated.">
            <Input id="i-rename" value={rename} onChange={(e) => setRename(e.target.value)} placeholder="email=contact_email" />
          </Field>
          <div className="grid grid-cols-2 gap-3">
            <Field id="i-schedule" label="Schedule (cron)">
              <Input id="i-schedule" value={form.schedule} onChange={(e) => set({ schedule: e.target.value })} />
            </Field>
            <Field id="i-reconcile" label="Reconcile every (hours, 0 never)">
              <Input id="i-reconcile" inputMode="numeric" value={String(form.reconcile_hours)} onChange={(e) => set({ reconcile_hours: Number(e.target.value) || 0 })} />
            </Field>
          </div>
          {error && <p className="text-destructive text-sm">{error}</p>}
        </div>
        <DialogFooter>
          <Button variant="ghost" onClick={() => onOpenChange(false)}>
            Cancel
          </Button>
          <Button disabled={!form.id || !form.name || !form.source_connection_id || !form.destination_tessellation} onClick={() => void save()}>
            Create import
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function ImportRow({ job, canAct, isAdmin, onDeleted }: { job: ImportJob; canAct: boolean; isAdmin: boolean; onDeleted: () => void }) {
  const status = usePoll<ImportStatus>(() => api.importStatus(job.id), 5000, [job.id])
  const [preview, setPreview] = useState<ImportPreview | null>(null)
  const [deleting, setDeleting] = useState(false)
  const s = status.data
  const run = async (reconcile: boolean) => {
    try {
      await api.runImport(job.id, reconcile)
      toast.success(reconcile ? "Reconciliation started." : "Run started.")
      status.refresh()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }
  const counts = s?.running ? s.counts : s?.last_counts
  return (
    <div className="grid gap-1 rounded-md border p-3 text-sm">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-medium">{job.name}</span>
          <Badge variant={job.enabled ? "secondary" : "destructive"}>{job.enabled ? "scheduled" : "paused"}</Badge>
          {s?.running && <Badge variant="outline">running: {s.phase}</Badge>}
          {s?.last_error && <Badge variant="destructive">{s.last_error}</Badge>}
        </div>
        <div className="flex flex-wrap gap-1">
          <Button
            size="sm"
            variant="ghost"
            onClick={() =>
              void api
                .previewImport(job.id)
                .then(setPreview)
                .catch((e) => toast.error(errorMessage(e)))
            }
          >
            <IconEye /> Preview
          </Button>
          {canAct && (
            <>
              <Button size="sm" variant="ghost" onClick={() => void run(false)}>
                <IconPlayerPlay /> Run now
              </Button>
              <Button size="sm" variant="ghost" onClick={() => void run(true)}>
                <IconRefresh /> Reconcile
              </Button>
            </>
          )}
          {isAdmin && (
            <Button size="sm" variant="ghost" onClick={() => setDeleting(true)}>
              <IconTrash />
            </Button>
          )}
        </div>
      </div>
      <div className="text-muted-foreground text-xs">
        {job.source_connection_id} → {job.destination_tessellation} · {job.fields.map((f) => (job.rename?.[f] ? `${f}→${job.rename[f]}` : f)).join(", ")} · {job.schedule}
      </div>
      {s && (
        <div className="text-xs">
          Last success {when(s.last_success)} · lag {s.lag_ms == null ? "backfill not finished" : formatLagMs(s.lag_ms)} · next run {when(s.next_run)}
          {counts &&
            ` · ${counts.created} created, ${counts.updated} updated, ${counts.unchanged} unchanged, ${counts.stale} stale, ${counts.rejected} rejected, ${counts.archived} archived, ${counts.merged} merged`}
        </div>
      )}
      {s?.recovery && <p className="text-xs">{s.recovery}</p>}
      {s && s.rejected.length > 0 && (
        <details className="text-xs">
          <summary className="cursor-pointer">{s.rejected.length} rejected contacts (retried by the next reconciliation)</summary>
          <div className="mt-1 grid gap-0.5 font-mono">
            {s.rejected.map((r) => (
              <span key={r.source_id}>
                {r.source_id}: {r.code}
              </span>
            ))}
          </div>
        </details>
      )}
      <Dialog open={!!preview} onOpenChange={(o) => !o && setPreview(null)}>
        <DialogContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>Import preview: {job.name}</DialogTitle>
            <DialogDescription>The first contacts as they would be stored (CRM API {preview?.api_version}). Nothing is written.</DialogDescription>
          </DialogHeader>
          <pre className="bg-muted max-h-96 overflow-auto rounded-md p-3 text-xs">{JSON.stringify(preview?.documents ?? [], null, 2)}</pre>
        </DialogContent>
      </Dialog>
      <ConfirmDialog
        open={deleting}
        onOpenChange={setDeleting}
        title={`Delete ${job.name}?`}
        description="Its checkpoint and rejected records go too; imported documents stay."
        confirmLabel="Delete"
        onConfirm={async () => {
          await api.deleteImportJob(job.id)
          onDeleted()
        }}
      />
    </div>
  )
}

function ImportsCard({
  jobs,
  connections,
  reload,
  canAct,
  isAdmin,
}: {
  jobs: ImportJob[]
  connections: IntegrationConnection[]
  reload: () => void
  canAct: boolean
  isAdmin: boolean
}) {
  const [creating, setCreating] = useState(false)
  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-2">
        <div className="grid gap-1.5">
          <CardTitle>HubSpot imports</CardTitle>
          <CardDescription>Contacts copied into HexDB on a schedule, one way, as the connection user.</CardDescription>
        </div>
        {isAdmin && (
          <Button size="sm" disabled={!connections.some((c) => c.provider === "hubspot")} onClick={() => setCreating(true)}>
            <IconPlus /> New import
          </Button>
        )}
      </CardHeader>
      <CardContent className="grid gap-2">
        {jobs.length === 0 && <p className="text-muted-foreground text-sm">No imports yet.</p>}
        {jobs.map((job) => (
          <ImportRow key={job.id} job={job} canAct={canAct} isAdmin={isAdmin} onDeleted={reload} />
        ))}
      </CardContent>
      {creating && <ImportDialog open onOpenChange={setCreating} connections={connections} onSaved={reload} />}
    </Card>
  )
}

export function IntegrationsPage() {
  const { me } = useAuth()
  const isAdmin = !!me?.is_admin
  const canAct = isAdmin || (me?.permissions ?? []).includes("integrations")
  const connections = usePoll(() => api.integrationConnections(), 0)
  const rules = usePoll(() => api.notificationRules(), 0)
  const jobs = usePoll(() => api.importJobs(), 0)
  const reload = () => {
    connections.refresh()
    rules.refresh()
    jobs.refresh()
  }
  const error = connections.error ?? rules.error ?? jobs.error
  return (
    <div className="mx-auto grid w-full max-w-7xl min-w-0 gap-5 p-4 sm:p-6 lg:p-8">
      {error && <p className="text-destructive text-sm">{errorMessage(error)}</p>}
      <Tabs defaultValue="mcp" className="min-w-0 gap-5">
        <TabsList className="max-w-full justify-start overflow-x-auto">
          <TabsTrigger value="mcp">Tess sources</TabsTrigger>
          <TabsTrigger value="deliveries">Deliveries</TabsTrigger>
          <TabsTrigger value="connections">Connections</TabsTrigger>
          <TabsTrigger value="rules">Slack rules</TabsTrigger>
          <TabsTrigger value="imports">HubSpot imports</TabsTrigger>
        </TabsList>
        <TabsContent value="deliveries">
          <DeliveriesCard canAct={canAct} isAdmin={isAdmin} />
        </TabsContent>
        <TabsContent value="connections">
          <ConnectionsCard connections={connections.data ?? []} reload={reload} canAct={canAct} isAdmin={isAdmin} />
        </TabsContent>
        <TabsContent value="rules">
          <RulesCard rules={rules.data ?? []} connections={connections.data ?? []} reload={reload} isAdmin={isAdmin} />
        </TabsContent>
        <TabsContent value="imports">
          <ImportsCard jobs={jobs.data ?? []} connections={connections.data ?? []} reload={reload} canAct={canAct} isAdmin={isAdmin} />
        </TabsContent>
        <TabsContent value="mcp">
          <McpServersCard canAct={canAct} isAdmin={isAdmin} />
        </TabsContent>
      </Tabs>
    </div>
  )
}
