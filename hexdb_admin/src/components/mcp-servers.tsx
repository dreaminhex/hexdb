import { useState } from "react"
import { IconKey, IconListCheck, IconPlayerPause, IconPlayerPlay, IconPlugConnected, IconPlus, IconTrash } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { McpSignIn } from "@/components/mcp-sign-in"
import { ConfirmDialog } from "@/components/confirm-dialog"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Checkbox } from "@/components/ui/checkbox"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Textarea } from "@/components/ui/textarea"
import { usePoll } from "@/hooks/use-poll"
import { api, errorMessage, type McpAuth, type McpConnection, type McpDiscovery, type McpPolicy, type McpProvider } from "@/lib/api"

const CUSTOM: McpProvider = { id: "custom", name: "Custom server", endpoint: "", auth: ["none", "bearer", "oauth"], docs: "" }

const AUTH_LABELS: Record<McpAuth, string> = {
  none: "No sign-in",
  bearer: "Access token",
  client_credentials: "OAuth service account",
  oauth: "Each user signs in (OAuth)",
}

/** Providers whose reads name something: what to list, and an example. */
const RESOURCES: Record<string, { label: string; hint: string; example: string }> = {
  github: { label: "Repository it may read", hint: "HexDB 3.3 reads the latest release of dreaminhex/hexdb, and no other repository.", example: "dreaminhex/hexdb" },
  atlassian: {
    label: "Issues and pages it may read",
    hint: "One per line: your site, its cloud ID, then each Jira issue and each Confluence page as space ID/page ID. It can't read any other.",
    example: "site:example.atlassian.net\ncloud:00000000-0000-0000-0000-000000000000\njira:OPS-12\nconfluence:1001/2002",
  },
  stripe: { label: "Sandbox invoices it may read", hint: "One per line. Live invoices are refused.", example: "sandbox:in_example" },
  notion: { label: "Pages it may read", hint: "One page ID per line.", example: "00000000000000000000000000000000" },
  sentry: { label: "Issues it may read", hint: "One organization/project/issue per line, all in one project.", example: "example-org/web/WEB-12" },
  supabase: { label: "Development project it may read", hint: "One project. Only table and column names are read.", example: "development:abcdefghijklmnopqrst" },
  linear: { label: "Issues it may read", hint: "One issue per line.", example: "ENG-12" },
}

const lines = (text: string) =>
  text
    .split(/[\s,]+/)
    .map((s) => s.trim())
    .filter(Boolean)

const when = (ms: number) => new Date(ms).toLocaleString()

function RolePicker({ value, onChange }: { value: string[]; onChange: (roles: string[]) => void }) {
  const roles = usePoll(() => api.roles(), 0)
  if (roles.error) return <p className="text-destructive text-sm">{errorMessage(roles.error)}</p>
  return (
    <div className="grid max-h-40 grid-cols-2 gap-2 overflow-y-auto rounded-md border p-3">
      {(roles.data ?? [])
        .filter((r) => r.name !== "admin")
        .map((r) => (
          <label key={r.name} className="flex items-center gap-2 text-sm">
            <Checkbox checked={value.includes(r.name)} onCheckedChange={(on) => onChange(on === true ? [...value, r.name] : value.filter((v) => v !== r.name))} />
            {r.name}
          </label>
        ))}
    </div>
  )
}

function ServerDialog({ existing, providers, onClose, onSaved }: { existing: McpConnection | null; providers: McpProvider[]; onClose: () => void; onSaved: () => void }) {
  const choices = [...providers, CUSTOM]
  const [providerId, setProviderId] = useState(existing?.provider ?? choices[0].id)
  const provider = choices.find((p) => p.id === providerId) ?? CUSTOM
  const [id, setId] = useState(existing?.id ?? "")
  const [label, setLabel] = useState(existing?.label ?? "")
  const [endpoint, setEndpoint] = useState(existing?.endpoint ?? "")
  const [auth, setAuth] = useState<McpAuth>(existing?.auth ?? provider.auth[0])
  const [roles, setRoles] = useState<string[]>(existing?.roles ?? [])
  const [resources, setResources] = useState((existing?.resources ?? []).join("\n"))
  const [perDay, setPerDay] = useState(existing?.calls_per_day === undefined ? "" : String(existing.calls_per_day))
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const scope = RESOURCES[providerId]
  const custom = providerId === CUSTOM.id
  const moved = !!existing && custom && endpoint !== existing.endpoint

  const save = async () => {
    setBusy(true)
    setError(null)
    const scoped = scope ? { resources: lines(resources) } : {}
    try {
      if (existing)
        await api.updateMcpConnection(existing.id, {
          revision: existing.revision,
          label,
          roles,
          ...scoped,
          ...(moved ? { endpoint } : {}),
          ...(perDay ? { calls_per_day: Number(perDay) } : {}),
        })
      else await api.createMcpConnection({ id, provider: providerId, label, auth, roles, ...scoped, ...(custom ? { endpoint } : {}) })
      toast.success(existing ? "Saved." : "Added, and disabled until you enable it.")
      onSaved()
      onClose()
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>{existing ? `Edit ${existing.label}` : "Add an MCP server"}</DialogTitle>
          <DialogDescription>A new server starts disabled. Store its credential, test it and approve what it may read before you enable it.</DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          <div className="grid grid-cols-2 gap-3">
            <div className="grid gap-1.5">
              <Label htmlFor="m-provider">Provider</Label>
              <Select
                value={providerId}
                disabled={!!existing}
                onValueChange={(v) => {
                  setProviderId(v)
                  setAuth((choices.find((p) => p.id === v) ?? CUSTOM).auth[0])
                  setResources("")
                }}
              >
                <SelectTrigger id="m-provider">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {choices.map((p) => (
                    <SelectItem key={p.id} value={p.id}>
                      {p.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            <div className="grid gap-1.5">
              <Label htmlFor="m-auth">Sign-in</Label>
              <Select value={auth} disabled={!!existing || provider.auth.length === 1} onValueChange={(v) => setAuth(v as McpAuth)}>
                <SelectTrigger id="m-auth">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {provider.auth.map((a) => (
                    <SelectItem key={a} value={a}>
                      {AUTH_LABELS[a]}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            <div className="grid gap-1.5">
              <Label htmlFor="m-id">ID</Label>
              <Input id="m-id" value={id} disabled={!!existing} onChange={(e) => setId(e.target.value)} placeholder="company-jira" />
            </div>
            <div className="grid gap-1.5">
              <Label htmlFor="m-label">Label</Label>
              <Input id="m-label" value={label} onChange={(e) => setLabel(e.target.value)} placeholder="Jira and Confluence" />
            </div>
          </div>
          <div className="grid gap-1.5">
            <Label htmlFor="m-endpoint">Address</Label>
            <Input id="m-endpoint" value={custom ? endpoint : provider.endpoint} disabled={!custom} onChange={(e) => setEndpoint(e.target.value)} placeholder="https://mcp.example.com/mcp" />
            {moved && <p className="text-destructive text-xs">Changing the address disables the server and deletes its stored credentials.</p>}
          </div>
          {scope && (
            <div className="grid gap-1.5">
              <Label htmlFor="m-resources">{scope.label}</Label>
              <Textarea id="m-resources" rows={4} className="font-mono text-sm" value={resources} onChange={(e) => setResources(e.target.value)} placeholder={scope.example} />
              <p className="text-muted-foreground text-xs">{scope.hint}</p>
            </div>
          )}
          {existing?.calls_per_day !== undefined && (
            <div className="grid gap-1.5">
              <Label htmlFor="m-per-day">Most calls per day</Label>
              <Input id="m-per-day" type="number" min={1} max={100000} value={perDay} onChange={(e) => setPerDay(e.target.value)} />
            </div>
          )}
          <div className="grid gap-1.5">
            <Label>Roles whose users may use it</Label>
            <RolePicker value={roles} onChange={setRoles} />
            <p className="text-muted-foreground text-xs">Administrators always may.</p>
          </div>
          {error && <p className="text-destructive text-sm">{error}</p>}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            Cancel
          </Button>
          <Button disabled={busy || !label || (!existing && !id) || (custom && !endpoint)} onClick={() => void save()}>
            {existing ? "Save" : "Add"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function CredentialDialog({ server, onClose }: { server: McpConnection; onClose: () => void }) {
  const stored = usePoll(() => api.mcpCredentials(server.id), 0, [server.id])
  const [token, setToken] = useState("")
  const [clientId, setClientId] = useState("")
  const [clientSecret, setClientSecret] = useState("")
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [removing, setRemoving] = useState(false)
  const shared = stored.data?.find((c) => c.shared)
  const personal = (stored.data ?? []).filter((c) => !c.shared).length
  // With OAuth, what's stored here is the registered application; each user then signs in through it.
  const app = server.auth === "oauth"
  const account = app || server.auth === "client_credentials"

  const save = async () => {
    setBusy(true)
    setError(null)
    try {
      const saved = await api.putMcpCredential(server.id, { kind: server.auth, shared: true, ...(account ? { client_id: clientId, ...(clientSecret ? { client_secret: clientSecret } : {}) } : { token }) })
      setToken("")
      setClientId("")
      setClientSecret("")
      toast.success(`Credential stored (version ${saved.version}).`)
      stored.refresh()
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle>
            {app ? "OAuth application" : "Credential"} for {server.label}
          </DialogTitle>
          <DialogDescription>
            {app
              ? "The application you registered with the provider. It reads nothing itself: each user signs in through it with their own account. Encrypted when saved and never shown again."
              : "Encrypted when saved and never shown again. Everyone this server's roles allow uses it, so give it read-only access to no more than they may see."}
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border p-3 text-sm">
            {stored.error ? (
              <span className="text-destructive">{errorMessage(stored.error)}</span>
            ) : shared ? (
              <>
                <span>
                  <Badge variant={shared.state === "connected" ? "secondary" : "destructive"}>{shared.state === "connected" ? "stored" : "enter again"}</Badge> version {shared.version}, {when(shared.updated)}
                </span>
                <Button size="sm" variant="ghost" onClick={() => setRemoving(true)}>
                  <IconTrash /> Remove
                </Button>
              </>
            ) : (
              <span className="text-muted-foreground">{stored.data ? app ? "No application stored." : "No shared credential stored." : "Loading..."}</span>
            )}
          </div>
          {shared?.state === "reconnect_needed" && <p className="text-destructive text-sm">This lattice was restored or cloned, so the stored credential isn't used. Enter it again.</p>}
          {personal > 0 && (
            <p className="text-muted-foreground text-xs">
              {app ? `${personal} user(s) have signed in. Replacing the application signs them out.` : `${personal} user(s) stored their own, which is used instead of this one for them.`}
            </p>
          )}
          {app && (
            <div className="grid gap-1.5">
              <Label htmlFor="k-callback">Callback address to register with the provider</Label>
              <Input id="k-callback" readOnly value={`${window.location.origin}/integrations/mcp/oauth/callback`} onFocus={(e) => e.target.select()} className="font-mono text-xs" />
              <p className="text-muted-foreground text-xs">
                This is right when you're on the lattice's public https address, and <code>email.link_url</code> (Configuration page) is that address too.
              </p>
            </div>
          )}
          {account ? (
            <>
              <div className="grid gap-1.5">
                <Label htmlFor="k-id">Client ID</Label>
                <Input id="k-id" type="password" autoComplete="off" value={clientId} onChange={(e) => setClientId(e.target.value.trim())} />
              </div>
              <div className="grid gap-1.5">
                <Label htmlFor="k-secret">{app ? "Client secret (if the provider gave you one)" : "Client secret"}</Label>
                <Input id="k-secret" type="password" autoComplete="off" value={clientSecret} onChange={(e) => setClientSecret(e.target.value.trim())} />
              </div>
            </>
          ) : (
            <div className="grid gap-1.5">
              <Label htmlFor="k-token">Access token</Label>
              <Input id="k-token" type="password" autoComplete="off" value={token} onChange={(e) => setToken(e.target.value.trim())} />
            </div>
          )}
          {error && <p className="text-destructive text-sm">{error}</p>}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            Close
          </Button>
          <Button disabled={busy || (account ? !clientId || (!app && !clientSecret) : !token)} onClick={() => void save()}>
            {shared ? "Replace" : "Store"}
          </Button>
        </DialogFooter>
        <ConfirmDialog
          open={removing}
          onOpenChange={setRemoving}
          title={app ? "Remove the application?" : "Remove the shared credential?"}
          description="HexDB stops using it at once. The provider still accepts it until you revoke it there."
          confirmLabel="Remove"
          onConfirm={async () => {
            await api.deleteMcpCredential(server.id, true)
            stored.refresh()
          }}
        />
      </DialogContent>
    </Dialog>
  )
}

const STATES = {
  new: { label: "not approved", note: "" },
  approved: { label: "approved", note: "" },
  changed: { label: "changed", note: "The provider changed this tool since it was approved, so it isn't used. Approving it again accepts the tool as it is now." },
  missing: { label: "not offered", note: "The server doesn't offer this tool to this credential." },
  incompatible: { label: "doesn't fit", note: "This tool needs something HexDB doesn't send, so it can't be used." },
} as const

type Found = McpDiscovery["operations"][number]
/** A custom tool's limits as typed: one identifier and one field name per line. */
type Limits = { values: string; fields: string }

/** The limits for a custom server's tool, which HexDB knows nothing about. */
function PolicyFields({ operation, value, onChange }: { operation: Found; value: Limits; onChange: (limits: Limits) => void }) {
  return (
    <div className="grid gap-2 border-t pt-2 sm:grid-cols-2">
      <div className="grid gap-1.5">
        <Label htmlFor={`v-${operation.id}`} className="text-xs">
          Values it may send as <code>{operation.argument}</code>
        </Label>
        <Textarea id={`v-${operation.id}`} rows={3} className="font-mono text-xs" value={value.values} onChange={(e) => onChange({ ...value, values: e.target.value })} placeholder="item-42" />
      </div>
      <div className="grid gap-1.5">
        <Label htmlFor={`f-${operation.id}`} className="text-xs">
          Fields that may come back
        </Label>
        <Textarea id={`f-${operation.id}`} rows={3} className="font-mono text-xs" value={value.fields} onChange={(e) => onChange({ ...value, fields: e.target.value })} placeholder="status" />
      </div>
      <p className="text-muted-foreground text-xs sm:col-span-2">One per line. Nothing else is sent, and everything else in the answer is dropped.</p>
    </div>
  )
}

/** What a server may be used for: nothing until an administrator approves it here. */
function OperationsDialog({ server, onClose, onSaved }: { server: McpConnection; onClose: () => void; onSaved: () => void }) {
  const found = usePoll(() => api.discoverMcp(server.id), 0, [server.id])
  // Until changed here, what's approved and unchanged stays ticked; a changed tool has to be ticked again.
  const [chosen, setChosen] = useState<string[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const operations = found.data?.operations ?? []
  const ticked = chosen ?? operations.filter((o) => o.state === "approved").map((o) => o.id)
  const custom = server.provider === CUSTOM.id
  const [limits, setLimits] = useState<Record<string, Limits>>(() =>
    Object.fromEntries((server.operations ?? []).flatMap((o) => (o.policy ? [[o.id, { values: o.policy.values.join("\n"), fields: o.policy.fields.join("\n") }]] : []))),
  )
  const limitsOf = (id: string) => limits[id] ?? { values: "", fields: "" }
  const policy = (o: Found): McpPolicy => ({ argument: o.argument ?? "", values: lines(limitsOf(o.id).values), fields: lines(limitsOf(o.id).fields) })
  const unlimited = custom && operations.some((o) => ticked.includes(o.id) && (!policy(o).values.length || !policy(o).fields.length))

  const save = async () => {
    setBusy(true)
    setError(null)
    try {
      const approved = operations.flatMap((o) => (ticked.includes(o.id) && o.fingerprint ? [{ id: o.id, fingerprint: o.fingerprint, ...(custom ? { policy: policy(o) } : {}) }] : []))
      await api.updateMcpConnection(server.id, { revision: server.revision, operations: approved })
      toast.success(approved.length ? "Approved." : "Nothing is approved now.")
      onSaved()
      onClose()
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>What {server.label} may be used for</DialogTitle>
          <DialogDescription>
            HexDB asks the server which tools it offers now and calls none of them. Only what you approve here can be used, and only to read.
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3 text-sm">
          {found.loading && !found.data && <p className="text-muted-foreground">Asking the server...</p>}
          {found.error && <p className="text-destructive">{errorMessage(found.error)}</p>}
          {found.data && !found.data.ok && (
            <p className="text-destructive">
              The server couldn't be asked ({found.data.code}). {found.data.recovery}
            </p>
          )}
          {operations.map((o) => {
            const usable = o.state !== "missing" && o.state !== "incompatible"
            return (
              <div key={o.id} className="grid gap-2 rounded-md border p-3">
                <label className="flex items-start gap-3">
                  <Checkbox
                    className="mt-0.5"
                    checked={usable && ticked.includes(o.id)}
                    disabled={!usable}
                    onCheckedChange={(on) => setChosen(on === true ? [...ticked, o.id] : ticked.filter((id) => id !== o.id))}
                  />
                  <span className="grid gap-1">
                    <span className="flex flex-wrap items-center gap-2">
                      <span className="font-medium">{o.title}</span>
                      <Badge variant={o.state === "approved" ? "default" : o.state === "new" ? "outline" : "destructive"}>{STATES[o.state].label}</Badge>
                    </span>
                    <span className="text-muted-foreground font-mono text-xs">{o.tool}</span>
                    {STATES[o.state].note && <span className="text-xs">{STATES[o.state].note}</span>}
                    {o.says_read_only === false && <span className="text-xs">The server doesn't describe this tool as read-only. Check what the credential allows.</span>}
                  </span>
                </label>
                {custom && usable && ticked.includes(o.id) && <PolicyFields operation={o} value={limitsOf(o.id)} onChange={(l) => setLimits((all) => ({ ...all, [o.id]: l }))} />}
              </div>
            )
          })}
          {found.data?.ok && operations.length === 0 && <p className="text-muted-foreground">HexDB has no reads for this server yet, so there is nothing to approve.</p>}
          {custom && operations.length > 0 && (
            <p className="text-muted-foreground text-xs">HexDB doesn't know this server. Check what each tool really does before you approve it: its name and description are the server's own claims.</p>
          )}
          {!!found.data?.other_tools && (
            <p className="text-muted-foreground text-xs">
              The server offers {found.data.other_tools} other {found.data.other_tools === 1 ? "tool" : "tools"}, which HexDB never uses.
            </p>
          )}
          {error && <p className="text-destructive">{error}</p>}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            Cancel
          </Button>
          <Button disabled={busy || !operations.length || unlimited} onClick={() => void save()}>
            Save approvals
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/** The Integrations page's MCP servers: which there are, who may use them, their credentials and tests. */
export function McpServersCard({ canAct, isAdmin }: { canAct: boolean; isAdmin: boolean }) {
  const servers = usePoll(() => api.mcpConnections(), 0)
  const providers = usePoll(() => api.mcpProviders(), 0)
  const [editing, setEditing] = useState<McpConnection | null | undefined>(undefined)
  const [credential, setCredential] = useState<McpConnection | null>(null)
  const [reviewing, setReviewing] = useState<McpConnection | null>(null)
  const [deleting, setDeleting] = useState<McpConnection | null>(null)
  const [testing, setTesting] = useState<string | null>(null)
  const error = servers.error ?? providers.error

  const test = async (s: McpConnection) => {
    setTesting(s.id)
    try {
      const result = await api.testMcpConnection(s.id)
      if (result.ok) toast.success(`${s.label} answered in ${result.elapsed_ms} ms, offering ${result.tools} tools.`)
      else toast.error(`Test failed (${result.code}). ${result.recovery ?? ""}`)
      servers.refresh()
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setTesting(null)
    }
  }
  const turn = async (s: McpConnection, enabled: boolean) => {
    try {
      await api.updateMcpConnection(s.id, { revision: s.revision, enabled })
      toast.success(enabled ? "Enabled." : "Disabled.")
    } catch (e) {
      toast.error(errorMessage(e))
    }
    servers.refresh()
  }

  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-2">
        <div className="grid gap-1.5">
          <CardTitle>MCP servers</CardTitle>
          <CardDescription>
            Other companies' MCP servers this lattice may connect to. Nothing is sent to any of them while integrations.mcp.enabled is off (Configuration page).
          </CardDescription>
        </div>
        {isAdmin && (
          <Button size="sm" disabled={!providers.data} onClick={() => setEditing(null)}>
            <IconPlus /> Add server
          </Button>
        )}
      </CardHeader>
      <CardContent className="grid gap-2">
        {error && <p className="text-destructive text-sm">{errorMessage(error)}</p>}
        {servers.data?.length === 0 && <p className="text-muted-foreground text-sm">No MCP servers yet.</p>}
        {(servers.data ?? []).map((s) => (
          <div key={s.id} className="grid gap-1 rounded-md border p-3 text-sm">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-medium">{s.label}</span>
                <Badge variant="outline">{providers.data?.find((p) => p.id === s.provider)?.name ?? "Custom server"}</Badge>
                <Badge variant={s.enabled ? "default" : "secondary"}>{s.enabled ? "enabled" : "disabled"}</Badge>
              </div>
              <div className="flex flex-wrap gap-1">
                {canAct && (
                  <Button size="sm" variant="ghost" disabled={testing === s.id} onClick={() => void test(s)}>
                    <IconPlugConnected /> Test
                  </Button>
                )}
                {isAdmin && s.auth !== "none" && (
                  <Button size="sm" variant="ghost" onClick={() => setCredential(s)}>
                    <IconKey /> {s.auth === "oauth" ? "Application" : "Credential"}
                  </Button>
                )}
                {canAct && s.auth === "oauth" && <McpSignIn id={s.id} label={s.label} onDone={() => servers.refresh()} />}
                {isAdmin && (
                  <Button size="sm" variant="ghost" onClick={() => setReviewing(s)}>
                    <IconListCheck /> Reads
                  </Button>
                )}
                {s.enabled
                  ? canAct && (
                      <Button size="sm" variant="ghost" onClick={() => void turn(s, false)}>
                        <IconPlayerPause /> Disable
                      </Button>
                    )
                  : isAdmin && (
                      <Button size="sm" variant="ghost" onClick={() => void turn(s, true)}>
                        <IconPlayerPlay /> Enable
                      </Button>
                    )}
                {isAdmin && (
                  <Button size="sm" variant="ghost" onClick={() => setEditing(s)}>
                    Edit
                  </Button>
                )}
                {isAdmin && (
                  <Button size="sm" variant="ghost" aria-label={`Delete ${s.label}`} onClick={() => setDeleting(s)}>
                    <IconTrash />
                  </Button>
                )}
              </div>
            </div>
            <div className="text-muted-foreground text-xs">
              {s.id} · {s.endpoint} · {AUTH_LABELS[s.auth] ?? s.auth} · roles: {s.roles.join(", ") || "administrators only"}
            </div>
            <div className="text-muted-foreground text-xs">
              Approved reads: {s.operations?.map((o) => o.id).join(", ") || "none, so it isn't used yet"}
              {RESOURCES[s.provider] ? ` · limited to: ${s.resources?.join(", ") || "nothing yet"}` : ""}
            </div>
            <div className={`text-xs ${s.last_test && !s.last_test.ok ? "text-destructive" : "text-muted-foreground"}`}>
              {s.last_test ? `Last test ${when(s.last_test.at)}: ${s.last_test.ok ? "passed" : s.last_test.code}` : "Not tested yet"}
            </div>
          </div>
        ))}
      </CardContent>
      {editing !== undefined && providers.data && <ServerDialog existing={editing} providers={providers.data} onClose={() => setEditing(undefined)} onSaved={() => servers.refresh()} />}
      {reviewing && <OperationsDialog server={reviewing} onClose={() => setReviewing(null)} onSaved={() => servers.refresh()} />}
      {credential && <CredentialDialog server={credential} onClose={() => setCredential(null)} />}
      <ConfirmDialog
        open={!!deleting}
        onOpenChange={(o) => !o && setDeleting(null)}
        title={`Delete ${deleting?.label}?`}
        description="Every credential stored for it is deleted too. Revoke them at the provider as well."
        confirmLabel="Delete"
        confirmText={deleting?.id}
        onConfirm={async () => {
          if (deleting) await api.deleteMcpConnection(deleting.id)
          servers.refresh()
        }}
      />
    </Card>
  )
}
