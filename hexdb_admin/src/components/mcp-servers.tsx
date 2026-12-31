import { useEffect, useRef, useState } from "react"
import { IconArrowLeft, IconBooks, IconLayoutKanban, IconPlugConnected, IconShieldCheck, IconDotsVertical, IconPlus, IconTrash } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { useAuth } from "@/lib/auth"
import { SettingsLink } from "@/components/settings-link"
import { SourceExplorer } from "@/components/source-explorer"
import { McpSignIn } from "@/components/mcp-sign-in"
import { ConfirmDialog } from "@/components/confirm-dialog"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Checkbox } from "@/components/ui/checkbox"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Textarea } from "@/components/ui/textarea"
import { usePoll } from "@/hooks/use-poll"
import { api, errorMessage, type McpAuth, type McpConnection, type McpDiscovery, type McpPolicy, type McpProvider } from "@/lib/api"
import { accessText, atlassianResources, atlassianSite, itemLink, itemName, itemsOf, readItems, siteOf } from "@/lib/mcp-links"

const CUSTOM: McpProvider = { id: "custom", name: "Another MCP server", endpoint: "", auth: ["bearer", "none", "oauth"], docs: "" }
/** The lattice setting that lets any of this reach the network. */
const SWITCH = "integrations.mcp.enabled"

/** Ways to sign in, as the choice between them. */
const AUTH_LABELS: Record<McpAuth, string> = {
  none: "No sign-in",
  bearer: "Access token",
  basic: "API key and secret",
  client_credentials: "Client ID and secret",
  oauth: "Each person signs in with their own account",
}

/** What each provider is for, and what to paste. Providers not listed here need nothing. */
const SETUP: Record<string, { about: string; token?: string; tokenHelp?: string; items?: string; example?: string; help?: string; endpoint?: string }> = {
  "microsoft-learn": { about: "Microsoft's public documentation" },
  github: {
    about: "The latest release",
    token: "Personal access token",
    tokenHelp: "Create one on GitHub under Settings, Developer settings, Personal access tokens. Read-only access to public repositories is enough.",
  },
  atlassian: {
    about: "Jira boards and Confluence spaces",
    items: "Atlassian access",
  },
  stripe: { about: "Test invoices", items: "Test invoices Tess may read", example: "https://dashboard.stripe.com/test/invoices/in_example", help: "Paste their links or IDs, one per line. Live invoices are refused." },
  notion: { about: "Pages", items: "Pages Tess may read", example: "https://www.notion.so/Plan-0123456789abcdef0123456789abcdef", help: "Paste their links, one per line." },
  sentry: { about: "Issues", items: "Issues Tess may read", example: "your-org/your-project/WEB-12", help: "Organization, project and issue, one per line, all in one project." },
  supabase: { about: "Table and column names", items: "Development project Tess may read", example: "https://supabase.com/dashboard/project/abcdefghijklmnopqrst", help: "Paste the project's link. Only table and column names are read, never rows." },
  linear: { about: "Issues", items: "Issues Tess may read", example: "https://linear.app/your-team/issue/ENG-12", help: "Paste their links, one per line." },
  aws: { about: "Public AWS documentation" },
  "azure-cosmos-db": {
    about: "Container names", token: "Microsoft Entra access token",
    tokenHelp: "Use a token for the hosted MCP server. Replace it when it expires.",
    endpoint: "https://account.region.dbinference.azure.com/mcp/cosmosdb",
    items: "Databases", example: "inventory", help: "Enter one database name per line. Grant permission to list collections.",
  },
  "google-bigquery": {
    about: "Table columns", token: "Google Cloud access token",
    tokenHelp: "Use an account that can read metadata for these tables. Replace the token when it expires.",
    items: "Tables", example: "demo-project.sales.orders", help: "Enter project.dataset.table, one per line.",
  },
  snowflake: {
    about: "Table columns", token: "Programmatic access token",
    endpoint: "https://org-account.snowflakecomputing.com/api/v2/databases/ANALYTICS/schemas/PUBLIC/mcp-servers/HEXDB",
    items: "Tables", example: "ANALYTICS.PUBLIC.ORDERS", help: "Enter database.schema.table, one per line. The server must expose the read-only hexdb_table_schema function described in the manual.",
  },
  databricks: {
    about: "Unity Catalog columns", token: "Workspace access token",
    endpoint: "https://workspace.cloud.databricks.com/api/2.0/mcp/functions/main/hexdb/table_schema",
    items: "Tables", example: "main.sales.orders", help: "Enter catalog.schema.table, one per line. Install the read-only main.hexdb.table_schema function described in the manual first.",
  },
  "mongodb-atlas": {
    about: "Cluster status and version", items: "Clusters", example: "0123456789abcdef01234567/Cluster0",
    help: "Use the client ID and secret of a read-only MCP configuration. Enter project ID/cluster name, one per line.",
  },
  neon: {
    about: "Project name, region and version", token: "Neon API key",
    items: "Project ID", example: "quiet-river-12345678", help: "Use one project per connection.",
  },
  "confluent-cloud": {
    about: "Kafka cluster status and region", items: "Kafka clusters", example: "env-abc12/lkc-xyz34",
    help: "Use a Cloud API key. Enter environment ID/cluster ID, one per line.",
  },
  custom: { about: "Any server, by its address" },
}
const nothing = { about: "" }

const secretName = (provider: string, auth: McpAuth) => (auth === "oauth" ? "OAuth application" : auth === "basic" ? "API key and secret" : auth === "client_credentials" ? "client ID and secret" : (SETUP[provider]?.token ?? "access token").toLowerCase())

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
    <div className="grid max-h-52 gap-3 overflow-y-auto rounded-md border p-4">
      {(roles.data ?? [])
        .filter((r) => r.name !== "admin")
        .map((r) => (
          <div key={r.name} className="flex items-start gap-3 text-sm">
            <label className="flex items-center gap-2 font-medium">
              <Checkbox checked={value.includes(r.name)} onCheckedChange={(on) => onChange(on === true ? [...value, r.name] : value.filter((v) => v !== r.name))} />
              {r.name}
            </label>
            <div className="text-muted-foreground text-xs leading-relaxed">
              <p className="text-foreground">{r.permissions.includes("chat") ? (r.permissions.includes("ai") ? "Ask Tess and send direct AI prompts" : "Ask Tess") : "Needs a separate role with chat permission"}</p>
              <details>
                <summary className="cursor-pointer underline underline-offset-2">What does {r.name} allow?</summary>
                <p className="mt-1">{r.description || "Custom role"}</p>
                <p>Permissions · {r.permissions.join(", ") || "None"}</p>
              </details>
            </div>
          </div>
        ))}
    </div>
  )
}

/** Who may use a server: administrators, and the roles chosen here. */
function WhoMayUse({ roles, onChange }: { roles: string[]; onChange: (roles: string[]) => void }) {
  const [some, setSome] = useState(roles.length > 0)
  const { me } = useAuth()
  return (
    <div className="grid gap-1.5">
      <Label htmlFor="m-who"><IconShieldCheck className="size-4" /> Who can use this source?</Label>
      <p className="text-muted-foreground text-xs leading-relaxed">Administrators always have access. Each selected role grants access to this source. A user also needs chat permission for Ask Tess. Shared credentials apply to everyone you allow.</p>
      {me?.demo_mode && <p className="bg-muted rounded-md p-3 text-sm leading-relaxed">Demo mode restricts external reads in Ask Tess to administrators. Selecting roles here won’t give shared Playground accounts access to these reads.</p>}
      <Select
        value={some ? "some" : "admins"}
        onValueChange={(v) => {
          setSome(v === "some")
          if (v !== "some") onChange([])
        }}
      >
        <SelectTrigger id="m-who" className="w-full">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value="admins">Only administrators</SelectItem>
          <SelectItem value="some">Administrators and selected roles</SelectItem>
        </SelectContent>
      </Select>
      {some && <RolePicker value={roles} onChange={onChange} />}
    </div>
  )
}

function AtlassianAccess({ value, onChange }: { value: string; onChange: (text: string) => void }) {
  const initial = lines(value)
  const [boards, setBoards] = useState(() => initial.filter((r) => r.startsWith("board:")).map((r) => r.slice(6)).join(", "))
  const [spaces, setSpaces] = useState(() => initial.filter((r) => r.startsWith("space:")).map((r) => r.slice(6)).join(", "))
  const [individual, setIndividual] = useState(() => initial.filter((r) => !/^(space|board):/.test(r)).join("\n"))
  const [showIndividual, setShowIndividual] = useState(!!individual)
  const { resources, problems } = readItems("atlassian", value)
  return (
    <section className="bg-muted/25 grid min-w-0 grid-cols-1 gap-4 rounded-xl border p-4">
      <div>
        <h3 className="text-sm font-semibold">What can Tess read?</h3>
        <p className="text-muted-foreground mt-1 text-xs leading-relaxed">Paste links or enter IDs separated by commas. Boards and spaces include new items automatically.</p>
      </div>
      <div className="grid gap-2">
        <Label htmlFor="m-boards"><IconLayoutKanban className="size-4" /> Jira boards</Label>
        <Input id="m-boards" placeholder="Board link or number, e.g. 2" value={boards} onChange={(e) => {
          setBoards(e.target.value)
          onChange(accessText(e.target.value, spaces, individual))
        }} />
        <p className="text-muted-foreground text-xs">Open issues and backlog items, including keys, summaries and status.</p>
      </div>
      <div className="grid gap-2">
        <Label htmlFor="m-spaces"><IconBooks className="size-4" /> Confluence spaces</Label>
        <Input id="m-spaces" placeholder="Space home link, key or ID" value={spaces} onChange={(e) => {
          setSpaces(e.target.value)
          onChange(accessText(boards, e.target.value, individual))
        }} />
        <p className="text-muted-foreground text-xs">Published page titles and IDs. Approve page reads to include text from a named page.</p>
      </div>
      <details open={showIndividual} onToggle={(e) => setShowIndividual(e.currentTarget.open)} className="border-t pt-3">
        <summary className="cursor-pointer text-sm font-medium">Individual issues or pages <span className="text-muted-foreground font-normal">(optional)</span></summary>
        <Textarea className="mt-2 text-sm" aria-label="Individual issues or pages" rows={2} placeholder="Issue keys, page IDs or links" value={individual} onChange={(e) => {
          setIndividual(e.target.value)
          onChange(accessText(boards, spaces, e.target.value))
        }} />
      </details>
      {!!problems.length && <p role="alert" className="text-destructive text-xs break-words">{problems[0].startsWith("invalid:") ? "Use the matching field for each link. For a whole board or space, copy its home address with no issue or page selected." : problems[0]}</p>}
      {!!resources.length && <div className="flex flex-wrap gap-1.5" role="status">{resources.map((item) => <Badge key={item} variant="secondary" className="max-w-full break-all whitespace-normal">{itemName(item)}</Badge>)}</div>}
    </section>
  )
}

function Endpoint({ url }: { url: string }) {
  return <p className="text-muted-foreground rounded-lg border px-3 py-2 text-xs leading-relaxed">MCP endpoint · provided automatically<br /><span className="text-foreground font-mono break-all">{url}</span></p>
}

function applies(id: string, resources: string[] = []) {
  const prefixes: Record<string, string[]> = { "jira.issue": ["jira:"], "jira.board": ["board:"], "confluence.page": ["confluence:", "space:"], "confluence.space": ["space:"] }
  return !prefixes[id] || resources.some((r) => prefixes[id].some((p) => r.startsWith(p)))
}

/** What a server may read, as pasted links, with what they were understood as. */
function ItemsField({ provider, value, onChange }: { provider: string; value: string; onChange: (text: string) => void }) {
  const setup = SETUP[provider] ?? nothing
  if (!setup.items) return null
  if (provider === "atlassian") return <AtlassianAccess value={value} onChange={onChange} />
  const read = readItems(provider, value)
  return (
    <div className="grid gap-1.5">
      <Label htmlFor="m-items">{setup.items}</Label>
      <Textarea id="m-items" rows={3} className="text-sm" value={value} onChange={(e) => onChange(e.target.value)} />
      <p className="text-muted-foreground text-xs">
        {setup.help} For example: <span className="break-all">{setup.example}</span>
      </p>
      {read.resources.length > 0 && (
        <p className="text-xs" role="status">
          Tess may read: {read.resources.map(itemName).join(", ")}
        </p>
      )}
      {read.problems.map((p) => (
        <p key={p} className="text-destructive text-xs break-all">
          {p}
        </p>
      ))}
    </div>
  )
}

/** What to store for the links given, or why they can't be stored yet. */
function scopeOf(provider: McpProvider, items: string, site: string, before: string[] = []): { resources: string[]; missing: string | null } {
  if (!SETUP[provider.id]?.items) return { resources: provider.only_resources ?? [], missing: null }
  const read = readItems(provider.id, items)
  if (read.problems.length) return { resources: [], missing: read.problems[0] }
  if (!read.resources.length) return { resources: [], missing: "Add at least one resource for Tess to read." }
  if (provider.id !== "atlassian") return { resources: read.resources, missing: null }
  const host = site.trim() ? atlassianSite(site) : read.site
  if (!host) return { resources: [], missing: "Give your Atlassian site, such as yourcompany.atlassian.net." }
  if (read.site && read.site !== host) return { resources: [], missing: `Those links are on ${read.site}, not ${host}.` }
  return { resources: atlassianResources(host, read.resources, before), missing: null }
}

function SiteField({ value, onChange }: { value: string; onChange: (site: string) => void }) {
  return (
    <div className="grid gap-1.5">
      <Label htmlFor="m-site">Your Atlassian site</Label>
      <Input id="m-site" value={value} onChange={(e) => onChange(e.target.value)} onBlur={() => onChange(atlassianSite(value) ?? value)} />
      <p className="text-muted-foreground text-xs">For example: yourcompany.atlassian.net</p>
    </div>
  )
}

/** An ID nobody has to think of: the provider's, or the server's name, and a number if that's taken. */
function freeId(provider: string, label: string, taken: string[]): string {
  const base = provider === CUSTOM.id ? label.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 50) || "server" : provider
  let id = base
  for (let n = 2; taken.includes(id); n++) id = `${base}-${n}`
  return id
}

/** Connect a server: choose it, paste what it needs, and it's stored and tested in one go. */
function ConnectDialog({ providers, taken, on, onClose, onChanged, onConnected }: { providers: McpProvider[]; taken: string[]; on: boolean; onClose: () => void; onChanged: () => void; onConnected: (server: McpConnection) => void }) {
  const [provider, setProvider] = useState<McpProvider | null>(null)
  // Closing the form is its Cancel, which removes what a failed attempt left behind.
  const cancel = useRef(onClose)
  return (
    <Dialog open onOpenChange={(o) => !o && (provider ? cancel.current() : onClose())}>
      <DialogContent className="max-h-[90vh] grid-cols-1 gap-5 overflow-y-auto p-5 sm:max-w-xl sm:p-7 [&_textarea]:min-w-0 [&_textarea]:[field-sizing:fixed] [&_.grid]:min-w-0" onInteractOutside={(e) => provider && e.preventDefault()}>
        {provider ? (
          <ConnectForm key={provider.id} provider={provider} taken={taken} on={on} onCancelable={(how) => (cancel.current = how)} onBack={() => setProvider(null)} onClose={onClose} onChanged={onChanged} onConnected={onConnected} />
        ) : (
          <>
            <DialogHeader>
              <DialogTitle>What should Tess connect to?</DialogTitle>
              <DialogDescription>Tess only reads, and only what you allow.</DialogDescription>
            </DialogHeader>
            <div className="grid gap-2 sm:grid-cols-2">
              {[...providers, CUSTOM].map((p) => (
                <button key={p.id} type="button" onClick={() => setProvider(p)} className="hover:bg-accent focus-visible:ring-ring grid gap-0.5 rounded-md border p-3 text-left focus-visible:ring-2 focus-visible:outline-none">
                  <span className="text-sm font-medium">{p.name}</span>
                  <span className="text-muted-foreground text-xs">{SETUP[p.id]?.about}</span>
                </button>
              ))}
            </div>
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}

function ConnectForm({
  provider,
  taken,
  on,
  onCancelable,
  onBack,
  onClose,
  onChanged,
  onConnected,
}: {
  provider: McpProvider
  taken: string[]
  on: boolean
  /** Told how to cancel, for the dialog's own close button and Escape. */
  onCancelable: (cancel: () => void) => void
  onBack: () => void
  onClose: () => void
  onChanged: () => void
  onConnected: (server: McpConnection) => void
}) {
  const setup = SETUP[provider.id] ?? nothing
  const custom = provider.id === CUSTOM.id
  const needsEndpoint = custom || provider.requires_endpoint
  const [auth, setAuth] = useState<McpAuth>(provider.auth[0])
  const [label, setLabel] = useState(custom ? "" : provider.name)
  const [endpoint, setEndpoint] = useState("")
  const [site, setSite] = useState("")
  const [items, setItems] = useState("")
  const [token, setToken] = useState("")
  const [clientId, setClientId] = useState("")
  const [clientSecret, setClientSecret] = useState("")
  const [roles, setRoles] = useState<string[]>([])
  // Made by an attempt that then failed: the next one corrects it, and Cancel removes it.
  const [made, setMade] = useState<McpConnection | null>(null)
  const [signingIn, setSigningIn] = useState(false)
  const [doing, setDoing] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const account = auth === "client_credentials" || auth === "oauth" || auth === "basic"

  const missing = () => {
    if (!label.trim()) return "Give it a name."
    if (needsEndpoint && !endpoint.trim()) return "Give the server's MCP address."
    if (auth === "bearer" && !token) return `Paste the ${secretName(provider.id, auth)}.`
    if (auth === "bearer" && provider.id === "github" && !/^(github_pat_|gh[a-z]_|[0-9a-f]{40}$)/.test(token)) return "That isn't a GitHub token. They start with github_pat_ or ghp_."
    if (auth === "basic" && (!clientId || !clientSecret)) return "Paste the Cloud API key and secret."
    if (account && !clientId) return "Paste the client ID."
    if (auth === "client_credentials" && !clientSecret) return "Paste the client secret."
    return scopeOf(provider, items, site).missing
  }

  const discard = async () => {
    if (made) await api.deleteMcpConnection(made.id)
    setMade(null)
    onChanged()
  }
  const leave = async (then: () => void) => {
    setDoing("Canceling")
    try {
      await discard()
      then()
    } catch (e) {
      setError(errorMessage(e))
      setDoing(null)
    }
  }

  useEffect(() => {
    onCancelable(() => {
      if (!doing) void leave(onClose)
    })
  })

  const connect = async () => {
    const problem = missing()
    setError(problem)
    if (problem) return
    const { resources } = scopeOf(provider, items, site)
    const scope = { ...(resources.length ? { resources } : {}), ...(needsEndpoint ? { endpoint: endpoint.trim() } : {}) }
    setDoing("Connecting")
    try {
      if (!on) await api.saveConfig({ [SWITCH]: true }, { comment: "Connected an MCP server" })
      const server = made
        ? await api.updateMcpConnection(made.id, { revision: made.revision, label: label.trim(), roles, ...scope })
        : await api.createMcpConnection({ id: freeId(provider.id, label, taken), provider: provider.id, label: label.trim(), auth, roles, ...scope })
      setMade(server)
      if (auth !== "none")
        await api.putMcpCredential(server.id, { kind: auth, shared: true, ...(account ? { client_id: clientId, ...(clientSecret ? { client_secret: clientSecret } : {}) } : { token }) })
      onChanged()
      if (auth === "oauth") return setSigningIn(true)
      setDoing("Testing")
      const test = await api.testMcpConnection(server.id)
      if (test.ok) onConnected(server)
      else setError(`${provider.name} didn't accept the connection. ${test.recovery ?? ""} (${test.code})`)
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      setDoing(null)
    }
  }

  if (signingIn && made)
    return (
      <>
        <DialogHeader>
          <DialogTitle>Sign in to {made.label}</DialogTitle>
          <DialogDescription>A window opens at the provider. Sign in there with your own account, and this continues by itself.</DialogDescription>
        </DialogHeader>
        <McpSignIn id={made.id} label={made.label} size="default" onDone={() => onConnected(made)} />
        {error && <p className="text-destructive text-sm">{error}</p>}
        <DialogFooter>
          <Button variant="outline" disabled={!!doing} onClick={() => void leave(onClose)}>
            Cancel
          </Button>
        </DialogFooter>
      </>
    )

  return (
    <form
      className="grid min-w-0 grid-cols-1 gap-4"
      onSubmit={(e) => {
        e.preventDefault()
        void connect()
      }}
    >
      <DialogHeader>
        <DialogTitle className="flex items-center gap-1">
          <Button type="button" size="icon" variant="ghost" className="-ml-2" aria-label="Choose something else" disabled={!!doing} onClick={() => void leave(onBack)}>
            <IconArrowLeft />
          </Button>
          Connect {custom ? "an MCP server" : provider.name}
        </DialogTitle>
        <DialogDescription>
          {provider.only_resources?.length
            ? `Tess will be able to read the latest release of ${provider.only_resources.join(", ")}.`
            : auth === "none" && !custom
              ? "Nothing to fill in: it's public."
              : "Credentials are encrypted and never shown again. Only allow resources these roles may see."}
        </DialogDescription>
      </DialogHeader>
      {custom && (
        <div className="grid gap-1.5">
          <Label htmlFor="m-label">Name</Label>
          <Input id="m-label" value={label} onChange={(e) => setLabel(e.target.value)} />
        </div>
      )}
      {needsEndpoint ? (
        <div className="grid gap-1.5">
          <Label htmlFor="m-endpoint">MCP endpoint</Label>
          <Input id="m-endpoint" type="url" value={endpoint} onChange={(e) => setEndpoint(e.target.value)} />
          <p className="text-muted-foreground text-xs break-all">Enter your own server address. Example · {setup.endpoint ?? "https://mcp.example.com/mcp"}</p>
        </div>
      ) : <Endpoint url={provider.endpoint} />}
      {provider.docs && <a href={provider.docs} target="_blank" rel="noreferrer" className="text-xs underline">{provider.name} setup guide</a>}
      {provider.id === "atlassian" && <SiteField value={site} onChange={setSite} />}
      {provider.auth.length > 1 && (custom || auth !== provider.auth[0]) && <AuthField provider={provider} value={auth} disabled={!!made} onChange={setAuth} />}
      {auth === "bearer" && (
        <div className="grid gap-1.5">
          <Label htmlFor="m-token">{setup.token ?? "Access token"}</Label>
          <Input id="m-token" type="password" autoComplete="off" value={token} onChange={(e) => setToken(e.target.value.trim())} />
          {setup.tokenHelp && <p className="text-muted-foreground text-xs">{setup.tokenHelp}</p>}
        </div>
      )}
      {account && <AccountFields app={auth === "oauth"} basic={auth === "basic"} id={clientId} secret={clientSecret} onId={setClientId} onSecret={setClientSecret} />}
      <ItemsField
        provider={provider.id}
        value={items}
        onChange={(text) => {
          setItems(text)
          // The links say which site it is.
          const from = readItems(provider.id, text).site
          if (from && !site.trim()) setSite(from)
        }}
      />
      <WhoMayUse roles={roles} onChange={setRoles} />
      <details className="text-sm">
        <summary className="text-muted-foreground cursor-pointer text-xs">Name and sign-in options</summary>
        <div className="mt-3 grid gap-3">
          {!custom && (
            <div className="grid gap-1.5">
              <Label htmlFor="m-label">Name</Label>
              <Input id="m-label" value={label} onChange={(e) => setLabel(e.target.value)} />
            </div>
          )}
          {!custom && provider.auth.length > 1 && auth === provider.auth[0] && <AuthField provider={provider} value={auth} disabled={!!made} onChange={setAuth} />}
        </div>
      </details>
      {!on && <p className="text-muted-foreground text-xs">Connecting also turns on outside MCP servers for this lattice.</p>}
      {error && (
        <p className="text-destructive text-sm" role="alert">
          {error}
        </p>
      )}
      <DialogFooter>
        <Button type="button" variant="outline" disabled={!!doing} onClick={() => void leave(onClose)}>
          Cancel
        </Button>
        <Button type="submit" disabled={!!doing}>
          {doing ? `${doing}...` : "Connect"}
        </Button>
      </DialogFooter>
    </form>
  )
}

function AuthField({ provider, value, disabled, onChange }: { provider: McpProvider; value: McpAuth; disabled: boolean; onChange: (auth: McpAuth) => void }) {
  return (
    <div className="grid gap-1.5">
      <Label htmlFor="m-auth">How it signs in</Label>
      <Select value={value} disabled={disabled} onValueChange={(v) => onChange(v as McpAuth)}>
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
  )
}

/** A client ID and secret; for an application people sign in through, also the address to register. */
function AccountFields({ app, basic, id, secret, onId, onSecret }: { app: boolean; basic: boolean; id: string; secret: string; onId: (id: string) => void; onSecret: (secret: string) => void }) {
  return (
    <>
      {app && (
        <div className="grid gap-1.5">
          <Label htmlFor="k-callback">Callback address to register with the provider</Label>
          <Input id="k-callback" readOnly value={`${window.location.origin}/integrations/mcp/oauth/callback`} onFocus={(e) => e.target.select()} className="font-mono text-xs" />
          <p className="text-muted-foreground text-xs">
            This is right when you're on the lattice's public https address, and <SettingsLink topic="email" setting="email.link_url">the lattice's address in Settings</SettingsLink> is the same one.
          </p>
        </div>
      )}
      <div className="grid gap-1.5">
        <Label htmlFor="k-id">{basic ? "Cloud API key" : "Client ID"}</Label>
        <Input id="k-id" autoComplete="off" value={id} onChange={(e) => onId(e.target.value.trim())} />
      </div>
      <div className="grid gap-1.5">
        <Label htmlFor="k-secret">{app ? "Client secret (if the provider gave you one)" : basic ? "API secret" : "Client secret"}</Label>
        <Input id="k-secret" type="password" autoComplete="off" value={secret} onChange={(e) => onSecret(e.target.value.trim())} />
      </div>
    </>
  )
}

function EditDialog({ server, provider, onClose, onSaved, onReview }: { server: McpConnection; provider: McpProvider; onClose: () => void; onSaved: () => void; onReview: (c: McpConnection) => void }) {
  const before = server.resources ?? []
  const [label, setLabel] = useState(server.label)
  const [endpoint, setEndpoint] = useState(server.endpoint)
  const [site, setSite] = useState(siteOf(before))
  const [items, setItems] = useState(
    itemsOf(before)
      .map((r) => itemLink(r, siteOf(before)))
      .join("\n"),
  )
  const [roles, setRoles] = useState<string[]>(server.roles)
  const [perDay, setPerDay] = useState(server.calls_per_day === undefined ? "" : String(server.calls_per_day))
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const editableEndpoint = server.provider === CUSTOM.id || provider.requires_endpoint
  const moved = editableEndpoint && endpoint.trim() !== server.endpoint

  const save = async () => {
    const { resources, missing } = scopeOf(provider, items, site, before)
    setError(missing)
    if (missing) return
    setBusy(true)
    try {
      const saved = await api.updateMcpConnection(server.id, {
        revision: server.revision,
        label: label.trim(),
        roles,
        ...(resources.length ? { resources } : {}),
        ...(moved ? { endpoint } : {}),
        ...(perDay ? { calls_per_day: Number(perDay) } : {}),
      })
      onSaved()
      onClose()
      if (server.provider === "atlassian") onReview(saved)
      else toast.success("Saved.")
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-h-[90vh] grid-cols-1 gap-5 overflow-y-auto p-5 sm:max-w-xl sm:p-7 [&_textarea]:min-w-0 [&_textarea]:[field-sizing:fixed] [&_.grid]:min-w-0">
        <DialogHeader>
          <DialogTitle>Manage access · {server.label}</DialogTitle>
          <DialogDescription>Changes apply to everyone who can use this connection.</DialogDescription>
        </DialogHeader>
        <div className="grid gap-4">
          <div className="grid gap-1.5">
            <Label htmlFor="m-label">Name</Label>
            <Input id="m-label" value={label} onChange={(e) => setLabel(e.target.value)} />
          </div>
          {editableEndpoint && (
            <div className="grid gap-1.5">
              <Label htmlFor="m-endpoint">Address</Label>
              <Input id="m-endpoint" value={endpoint} onChange={(e) => setEndpoint(e.target.value)} />
              {moved && <p className="text-destructive text-xs">Changing the address disables this connection and removes its credentials and approved reads.</p>}
            </div>
          )}
          {!editableEndpoint && <details className="text-muted-foreground text-xs"><summary className="mb-2 cursor-pointer">MCP endpoint · set automatically</summary><span className="font-mono break-all">{server.endpoint}</span></details>}
          {server.provider === "atlassian" && <SiteField value={site} onChange={setSite} />}
          <ItemsField provider={server.provider} value={items} onChange={setItems} />
          <WhoMayUse roles={roles} onChange={setRoles} />
          {server.calls_per_day !== undefined && (
            <div className="grid gap-1.5">
              <Label htmlFor="m-per-day">Most reads per day</Label>
              <Input id="m-per-day" type="number" min={1} max={100000} value={perDay} onChange={(e) => setPerDay(e.target.value)} />
            </div>
          )}
          {error && (
            <p className="text-destructive text-sm" role="alert">
              {error}
            </p>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            Cancel
          </Button>
          <Button disabled={busy || !label.trim() || (editableEndpoint && !endpoint.trim())} onClick={() => void save()}>
            {server.provider === "atlassian" ? "Save and review reads" : "Save"}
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
  const account = app || server.auth === "client_credentials" || server.auth === "basic"

  const save = async () => {
    setBusy(true)
    setError(null)
    try {
      const saved = await api.putMcpCredential(server.id, { kind: server.auth, shared: true, ...(account ? { client_id: clientId, ...(clientSecret ? { client_secret: clientSecret } : {}) } : { token }) })
      setToken("")
      setClientId("")
      setClientSecret("")
      toast.success(`Stored (version ${saved.version}).`)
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
            Replace the {secretName(server.provider, server.auth)} for {server.label}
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
              <span className="text-muted-foreground">{stored.data ? "None stored." : "Loading..."}</span>
            )}
          </div>
          {shared?.state === "reconnect_needed" && <p className="text-destructive text-sm">This lattice was restored or cloned, so the stored credential isn't used. Enter it again.</p>}
          {personal > 0 && (
            <p className="text-muted-foreground text-xs">
              {app ? `${personal} user(s) have signed in. Replacing the application signs them out.` : `${personal} user(s) stored their own, which is used instead of this one for them.`}
            </p>
          )}
          {account ? (
            <AccountFields app={app} basic={server.auth === "basic"} id={clientId} secret={clientSecret} onId={setClientId} onSecret={setClientSecret} />
          ) : (
            <div className="grid gap-1.5">
              <Label htmlFor="k-token">{SETUP[server.provider]?.token ?? "Access token"}</Label>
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
  new: { label: "not allowed", note: "" },
  approved: { label: "allowed", note: "" },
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
  const custom = server.provider === CUSTOM.id
  // Setting up a provider HexDB knows: its reads start ticked, and the button is the approval.
  const first = !custom && !server.enabled && !server.operations?.length
  const ticked = chosen ?? operations.filter((o) => o.state === "approved" || ((first || server.provider === "atlassian") && o.state === "new" && applies(o.id, server.resources))).map((o) => o.id)
  const [limits, setLimits] = useState<Record<string, Limits>>(() =>
    Object.fromEntries((server.operations ?? []).flatMap((o) => (o.policy ? [[o.id, { values: o.policy.values.join("\n"), fields: o.policy.fields.join("\n") }]] : []))),
  )
  const limitsOf = (id: string) => limits[id] ?? { values: "", fields: "" }
  const policy = (o: Found): McpPolicy => ({ argument: o.argument ?? "", values: lines(limitsOf(o.id).values), fields: lines(limitsOf(o.id).fields) })
  // Allowing something is what turns a new server on; one turned off by hand stays off.
  const turnOn = !server.enabled && !server.operations?.length
  const unlimited = custom && operations.some((o) => ticked.includes(o.id) && (!policy(o).values.length || !policy(o).fields.length))

  const save = async () => {
    setBusy(true)
    setError(null)
    try {
      const approved = operations.flatMap((o) => (ticked.includes(o.id) && o.fingerprint ? [{ id: o.id, fingerprint: o.fingerprint, ...(custom ? { policy: policy(o) } : {}) }] : []))
      await api.updateMcpConnection(server.id, { revision: server.revision, operations: approved, ...(turnOn && approved.length ? { enabled: true } : {}) })
      toast.success(!approved.length ? "Tess may read nothing there now." : turnOn ? `${server.label} is on. Tess can use it now.` : "Saved.")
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
      <DialogContent className="max-h-[90vh] grid-cols-1 overflow-y-auto sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>What may Tess read in {server.label}?</DialogTitle>
          <DialogDescription>
            {itemsOf(server.resources ?? []).length ? `Only from ${itemsOf(server.resources ?? []).map(itemName).join(", ")}. ` : ""}Anything you leave unticked is never used.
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
          {operations.filter((o) => server.provider !== "atlassian" || applies(o.id, server.resources) || o.state === "approved").map((o) => {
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
                      {o.state !== "new" && <Badge variant={o.state === "approved" ? "default" : "destructive"}>{STATES[o.state].label}</Badge>}
                    </span>
                    <span className="text-muted-foreground font-mono text-xs break-all">{o.tool}</span>
                    {(o.id === "snowflake.table" || o.id === "databricks.table") && <span className="text-xs">Review the deployed function and its permissions before allowing this read.</span>}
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
          <Button disabled={busy || !operations.length || unlimited || (turnOn && !ticked.length)} onClick={() => void save()}>
            {turnOn ? "Allow and turn on" : "Save approved reads"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/** The Integrations page's MCP servers: what Tess is connected to, and setting one up. */
export function McpServersCard({ canAct, isAdmin }: { canAct: boolean; isAdmin: boolean }) {
  const { me } = useAuth()
  const servers = usePoll(() => api.mcpConnections(), 0)
  const providers = usePoll(() => api.mcpProviders(), 0)
  const config = usePoll(async () => (isAdmin ? await api.config() : null), 0)
  const [connecting, setConnecting] = useState(false)
  const [editing, setEditing] = useState<McpConnection | null>(null)
  const [credential, setCredential] = useState<McpConnection | null>(null)
  const [reviewing, setReviewing] = useState<McpConnection | null>(null)
  const [deleting, setDeleting] = useState<McpConnection | null>(null)
  const [testing, setTesting] = useState<string | null>(null)
  const error = servers.error ?? providers.error ?? config.error
  const on = config.data?.lattice[SWITCH] === true
  const providerOf = (s: McpConnection) => providers.data?.find((p) => p.id === s.provider) ?? CUSTOM

  const test = async (s: McpConnection) => {
    setTesting(s.id)
    try {
      const result = await api.testMcpConnection(s.id)
      if (result.ok) toast.success(`${s.label} connected in ${result.elapsed_ms} ms. Use Explore to check a live read.`)
      else toast.error(`${s.label} didn't work. ${result.recovery ?? ""} (${result.code})`)
      servers.refresh()
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setTesting(null)
    }
  }
  const change = async (work: () => Promise<unknown>, done: string) => {
    try {
      await work()
      toast.success(done)
    } catch (e) {
      toast.error(errorMessage(e))
    }
    servers.refresh()
    config.refresh()
  }
  const turn = (s: McpConnection, enabled: boolean) => change(() => api.updateMcpConnection(s.id, { revision: s.revision, enabled }), enabled ? `${s.label} is on.` : `${s.label} is off.`)

  return (
    <Card className="gap-5 py-5 sm:py-6">
      <CardHeader className="flex flex-wrap items-center justify-between gap-4 px-4 sm:px-6">
        <div className="grid gap-1.5">
          <CardTitle className="text-lg">Sources for Tess</CardTitle>
          <CardDescription>Choose what Tess can read and who can ask. Each source uses a read-only MCP connection.</CardDescription>
        </div>
        {isAdmin && (
          <Button size="sm" disabled={!providers.data || !servers.data || !config.data} onClick={() => setConnecting(true)}>
            <IconPlus /> Add source
          </Button>
        )}
      </CardHeader>
      <CardContent className="grid gap-4 px-4 sm:px-6">
        {error && <p className="text-destructive text-sm">{errorMessage(error)}</p>}
        {config.data && !on && !!servers.data?.length && (
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border p-3 text-sm">
            <span>Outside MCP servers are turned off for this whole lattice, so none of these are used.</span>
            <Button size="sm" onClick={() => void change(() => api.saveConfig({ [SWITCH]: true }, {}), "Outside MCP servers are on.")}>
              Turn on
            </Button>
          </div>
        )}
        {servers.data?.length === 0 && <div className="bg-muted/30 grid justify-items-center gap-3 rounded-xl border border-dashed px-6 py-10 text-center">
          <IconPlugConnected className="text-muted-foreground size-7" />
          <p className="font-medium">Connect Ask Tess to an external source</p>
          <p className="text-muted-foreground max-w-md text-sm">Add a source, sign in and review its reads. Until then Tess can only answer from this lattice.</p>
        </div>}
        {(servers.data ?? []).map((s) => {
          const unfinished = !s.enabled && !s.operations?.length
          const items = itemsOf(s.resources ?? [])
          const approved = new Set(s.operations?.map((o) => o.id))
          const boardReady = approved.has("jira.board") && items.some((r) => r.startsWith("board:"))
          const spaceReady = approved.has("confluence.space") && items.some((r) => r.startsWith("space:"))
          const advice = s.provider === "atlassian" && !boardReady
            ? "To ask about open issues, add a Jira board and approve its read."
            : s.provider === "atlassian" && !spaceReady
              ? "Add a Confluence space to browse its published pages."
              : ""
          return (
            <section key={s.id} className="grid min-w-0 gap-4 rounded-xl border p-4 text-sm sm:p-5">
              <div className="grid min-w-0 gap-3">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-base font-semibold break-all">{s.label}</span>
                  {s.label !== providerOf(s).name && <Badge variant="outline">{providerOf(s).name}</Badge>}
                  <Badge variant="secondary" className="gap-1.5"><span className={s.enabled && on ? "size-2 rounded-full bg-emerald-500" : "bg-muted-foreground size-2 rounded-full"} />{unfinished ? "Setup incomplete" : s.enabled && on ? "Enabled" : "Off"}</Badge>
                </div>
                <div className="flex flex-wrap gap-1.5">
                  {items.map((r) => <Badge key={r} variant="outline" className="max-w-full px-2.5 py-1 font-normal break-all whitespace-normal">{itemName(r)}</Badge>)}
                </div>
                <div className="text-muted-foreground flex flex-wrap items-center gap-x-5 gap-y-1 text-xs">
                  <span className="inline-flex items-center gap-1.5"><IconShieldCheck className="size-4" />{me?.demo_mode ? "Administrators only in demo mode" : s.roles.length ? `Administrators and ${s.roles.join(", ")}` : "Administrators only"}</span>
                  <span>{approved.size} approved {approved.size === 1 ? "read" : "reads"}</span>
                  {s.last_test?.ok && <span>Connected · {when(s.last_test.at)}</span>}
                </div>
                {advice && isAdmin && <p className="bg-muted/50 rounded-lg px-3 py-2.5 text-sm">{advice}</p>}
                {s.last_test && !s.last_test.ok && (
                  <div className="text-destructive text-xs">
                    Didn't work when tested {when(s.last_test.at)} ({s.last_test.code})
                  </div>
                )}
              </div>
              <div className="flex flex-wrap items-center gap-2 border-t pt-4">
                {canAct && on && s.enabled && approved.size > 0 && s.provider !== "custom" && <SourceExplorer only={s.id} />}
                {isAdmin && <Button size="sm" variant={unfinished ? "outline" : "default"} disabled={!providers.data} onClick={() => setEditing(s)}>Manage access</Button>}
                {!unfinished && isAdmin && <Button size="sm" variant="outline" onClick={() => setReviewing(s)}>Review reads</Button>}
                {canAct && <Button size="sm" variant="outline" disabled={testing === s.id} onClick={() => void test(s)}>{testing === s.id ? "Testing…" : "Test connection"}</Button>}
                {canAct && s.auth === "oauth" && <McpSignIn id={s.id} label={s.label} onDone={() => servers.refresh()} />}
                {isAdmin && unfinished && (
                  <Button size="sm" onClick={() => setReviewing(s)}>
                    Finish setup
                  </Button>
                )}
                {!unfinished && (s.enabled ? canAct : isAdmin) && (
                  <Button size="sm" variant="ghost" className="sm:ml-auto" aria-label={`Turn ${s.enabled ? "off" : "on"} ${s.label}`} onClick={() => void turn(s, !s.enabled)}>
                    Turn {s.enabled ? "off" : "on"}
                  </Button>
                )}
                {isAdmin && (
                  <DropdownMenu>
                    <DropdownMenuTrigger asChild>
                      <Button size="icon" variant="ghost" aria-label={`More for ${s.label}`}>
                        <IconDotsVertical />
                      </Button>
                    </DropdownMenuTrigger>
                    <DropdownMenuContent align="end">
                      {isAdmin && (
                        <>
                          {s.auth !== "none" && <DropdownMenuItem onSelect={() => setCredential(s)}>Replace the {secretName(s.provider, s.auth)}</DropdownMenuItem>}
                          <DropdownMenuSeparator />
                          <DropdownMenuItem variant="destructive" onSelect={() => setDeleting(s)}>
                            Delete
                          </DropdownMenuItem>
                        </>
                      )}
                    </DropdownMenuContent>
                  </DropdownMenu>
                )}
              </div>
            </section>
          )
        })}
      </CardContent>
      {connecting && providers.data && (
        <ConnectDialog
          providers={providers.data}
          taken={(servers.data ?? []).map((s) => s.id)}
          on={on}
          onClose={() => setConnecting(false)}
          onChanged={() => {
            servers.refresh()
            config.refresh()
          }}
          onConnected={(server) => {
            setConnecting(false)
            setReviewing(server)
            servers.refresh()
          }}
        />
      )}
      {editing && <EditDialog server={editing} provider={providerOf(editing)} onReview={setReviewing} onClose={() => setEditing(null)} onSaved={() => servers.refresh()} />}
      {reviewing && <OperationsDialog server={reviewing} onClose={() => setReviewing(null)} onSaved={() => servers.refresh()} />}
      {credential && <CredentialDialog server={credential} onClose={() => setCredential(null)} />}
      <ConfirmDialog
        open={!!deleting}
        onOpenChange={(o) => !o && setDeleting(null)}
        title={`Delete ${deleting?.label}?`}
        description="Every credential stored for it is deleted too. Revoke them at the provider as well."
        confirmLabel="Delete"
        onConfirm={async () => {
          if (deleting) await api.deleteMcpConnection(deleting.id)
          servers.refresh()
        }}
      />
    </Card>
  )
}
