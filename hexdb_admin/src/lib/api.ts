import type { DocumentPlan } from "@/lib/plan-label"
// Typed client for the HexDB REST API. Errors come back as ApiError, built
// from the server's `{"error": {"code", "message"}}` responses.

export class ApiError extends Error {
  status: number
  code: string

  constructor(status: number, code: string, message: string) {
    super(message)
    this.status = status
    this.code = code
  }
}

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  let response: Response
  try {
    response = await fetch(path, {
      method,
      headers: body === undefined ? { Accept: "application/json" } : { "Content-Type": "application/json", Accept: "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    })
  } catch (e) {
    throw new ApiError(0, "unreachable", `Could not reach HexDB: ${e instanceof Error ? e.message : String(e)}`)
  }
  if (response.status === 401 && !path.startsWith("/auth/login")) {
    // The session expired or was revoked; the app shows the sign-in screen.
    window.dispatchEvent(new Event(UNAUTHORIZED_EVENT))
  }
  if (response.status === 204) return undefined as T

  const text = await response.text()
  let json: unknown = undefined
  try {
    json = text ? JSON.parse(text) : undefined
  } catch {
    // Not JSON; handled below.
  }
  if (!response.ok) {
    const error = (json as { error?: { code?: string; message?: string } } | undefined)?.error
    throw new ApiError(response.status, error?.code ?? "error", error?.message ?? (text || response.statusText))
  }
  return json as T
}

const enc = encodeURIComponent

/** What a streamed chat answer sends as it goes (`POST /ai/chat` with `stream`). */
export type ChatEvent = { kind: "text"; text: string } | { kind: "lookup"; tool: string; tessellation: string | null }

/**
 * `POST /ai/chat` as server-sent events: `onEvent` hears the model's text as it's written and each
 * lookup (the text before a lookup wasn't the answer); resolves with the whole answer.
 */
async function streamChat(question: string, history: { role: "user" | "assistant"; content: string }[], connection: string | null, onEvent: (event: ChatEvent) => void): Promise<ChatAnswer> {
  let response: Response
  try {
    response = await fetch("/ai/chat", {
      method: "POST",
      headers: { "Content-Type": "application/json", Accept: "text/event-stream" },
      body: JSON.stringify({ question, history, stream: true, ...(connection ? { mcp_connection_id: connection } : {}) }),
    })
  } catch (e) {
    throw new ApiError(0, "unreachable", `Could not reach HexDB: ${e instanceof Error ? e.message : String(e)}`)
  }
  if (!response.ok || !response.body) {
    if (response.status === 401) window.dispatchEvent(new Event(UNAUTHORIZED_EVENT))
    const text = await response.text()
    let error: { code?: string; message?: string } | undefined
    try {
      error = (JSON.parse(text) as { error?: { code?: string; message?: string } }).error
    } catch {
      // Not JSON.
    }
    throw new ApiError(response.status, error?.code ?? "error", error?.message ?? (text || response.statusText))
  }
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader()
  let buffer = ""
  for (;;) {
    const { value, done } = await reader.read()
    if (done) break
    buffer += value
    let end: number
    while ((end = buffer.indexOf("\n\n")) >= 0) {
      const block = buffer.slice(0, end)
      buffer = buffer.slice(end + 2)
      const event = /^event:\s*(.*)$/m.exec(block)?.[1]?.trim()
      const data = /^data:\s*(.*)$/m.exec(block)?.[1]
      if (!event || data === undefined) continue
      const payload = JSON.parse(data) as Record<string, unknown>
      if (event === "text") onEvent({ kind: "text", text: String(payload.text ?? "") })
      else if (event === "lookup") onEvent({ kind: "lookup", tool: String(payload.tool ?? ""), tessellation: (payload.tessellation as string | null) ?? null })
      else if (event === "answer") return payload as unknown as ChatAnswer
      else if (event === "error") {
        const error = payload.error as { code?: string; message?: string } | undefined
        throw new ApiError(502, error?.code ?? "error", error?.message ?? "The answer failed.")
      }
    }
  }
  throw new ApiError(502, "error", "The answer ended before it was complete.")
}

/** Fired when any request comes back 401. */
export const UNAUTHORIZED_EVENT = "hexdb:unauthorized"

/** Something a role allows. read/write/manage apply to the granted tessellations; the rest apply everywhere. */
export type Action = "read" | "write" | "manage" | "upload" | "delete" | "restore" | "status" | "logs" | "audit" | "plugins" | "maintenance" | "admin" | "ai" | "chat" | "share" | "detokenize" | "integrations"

/** A sharing link, as its maker sees it. */
/** A malware scan's verdict, kept on every scanned file (`scan`). */
export interface ScanReport {
  /** clean, infected, or not_scanned (over every engine's size limit). */
  status: "clean" | "infected" | "not_scanned"
  detections: { engine: string; name: string }[]
  /** The engines that scanned it, with versions (ClamAV's includes its signature version). */
  engines: string[]
  skipped?: string[]
  scanned_at: string
  /** Set on a quarantined file an administrator released. */
  released_by?: string
  released_at?: string
}

/** An upload the scan flagged, kept on the Overseer (GET /quarantine). */
export interface QuarantinedFile {
  id: string
  tessellation: string
  path: string
  name: string
  size: number
  content_type: string
  sha256: string
  uploaded_by: string
  uploaded_at: string
  scan: ScanReport
}

/** `/status` `storage.scan`: null when scanning is off. */
export interface ScanStatus {
  /** False while the lattice setting files.scanning is off. */
  enabled?: boolean
  engines: { engine: string; version: string | null; reachable: boolean; error?: string }[]
  /** Why scanning is weaker than it should be (no ClamAV), if it is. */
  warning: string | null
  quarantined: number
  /** Rescans of stored files (when signatures change, or on request). */
  rescan?: { running: boolean; started_at?: string | null; finished_at?: string | null; fingerprint?: string | null; scanned: number; found: number; error?: string | null }
}

export interface ShareLink {
  code: string
  path: string
  tessellation: string
  file_id: string | null
  folder: string | null
  name: string
  created_by: string
  created_at: number
  expires_at: number | null
  password: boolean
  max_downloads: number | null
  downloads: number
  note: string
  expired: boolean
}

/** The public address of a sharing link. */
export function shareAddress(link: ShareLink): string {
  return `${window.location.origin}${link.path}`
}

/** `GET /ai/chat`: whether the chat is on for this user, and what's left today. */
export interface ChatStatus {
  enabled: boolean
  max_question_chars: number
  left: { user_today: number | null; client_today: number | null }
  limits?: { user_daily: number; client_daily: number; per_reply: number }
  /** External MCP connections this user may choose for a question; absent when there are none. */
  mcp_connections?: McpChoice[]
  /** Who the lookups' results go to, given with `mcp_connections`. */
  ai_provider?: string
}

export interface SourcePreview {
  operation: string
  resource: string | null
  code: string | null
  message: string | null
  content: Record<string, unknown> | null
  links: { title: string; url: string }[]
}

export interface McpChoice {
  operations?: string[]
  resources?: string[]
  links?: Record<string, string>
  auth: McpAuth
  id: string
  label: string
  provider: string
  provider_name: string
  state: "ready" | "credential_needed" | "reconnect_needed"
}

/** One lookup behind an answer that had an external connection to use. */
export type AnswerSource =
  | { kind: "local"; tool: string; tessellation: string | null; ok: boolean }
  | {
      kind: "external"
      connection: string
      provider: string
      operation: string
      resource: string | null
      links: { title: string; url: string }[]
      retrieved_at: number | null
      ok: boolean
      code: string | null
    }

/** `POST /ai/chat`. */
export interface ChatAnswer {
  answer: string
  /** An external lookup names its operation and resource instead of its input. */
  steps: { tool: string; input?: unknown; operation?: string; resource?: string | null; ok: boolean }[]
  /** With an external connection: false when something the answer needed couldn't be read. */
  complete?: boolean
  sources?: AnswerSource[]
  model: string
  tokens: { input: number; output: number }
  left: ChatStatus["left"]
  limits?: ChatStatus["limits"]
}

export interface ResolvedGrant {
  role: string
  tessellations: string[]
  permissions: Action[]
}

export interface Me {
  user_id: string
  login: string
  email_address: string
  roles: RoleGrant[]
  /** The roles' permissions, resolved by the server. */
  grants: ResolvedGrant[]
  /** Permissions that apply everywhere (status, logs, audit, ...). */
  permissions: Action[]
  is_admin: boolean
  credential: { kind: "session"; session_id: string; expires_at: number } | { kind: "api_key"; key_id: string } | { kind: "oauth"; issuer: string; subject: string }
  /** The hex runs in demo mode: everyone may view the shared settings (read-only). */
  demo_mode?: boolean
}

export interface MfaStatus {
  enabled: boolean
  backup_codes_left: number
  enrolling: boolean
}

export interface AuditEvent {
  time: number
  actor: string
  action: string
  target: string
  outcome: "ok" | "failed" | "denied"
  client: string
  hex: string
  details: Record<string, unknown>
}

export interface AuditQuery {
  actor?: string
  action?: string
  target?: string
  outcome?: string
  since?: number
  until?: number
  limit?: number
  offset?: number
}

export interface ApiKeyInfo {
  id: string
  name: string
  user_id: string
  login: string
  created: number
  /** Epoch seconds, or 0 for no expiry. */
  expires: number
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

export interface VertexStatus {
  id: number
  status: string
  bytes: number
  shards: number
  corrupt_shards_found: number
  shards_repaired: number
}

export interface TessellationMetrics {
  name: string
  kind: string
  document_count: number
  documents_in_ram: number
  documents_on_disk: number
  avg_document_size_bytes: number
  max_document_size_bytes: number
  min_document_size_bytes: number
  total_size_bytes: number
}

export interface LatticeHex {
  id: string
  name: string
  role: string
  /** "active" or "lost" (missed several discovery rounds). */
  status: string
  ip: string
  api_endpoint: string
  /** Configured role preference: auto, overseer, harvester, replicant or oracle. */
  preference: string
  last_seq: number
  last_seen: string | null
  is_self: boolean
  /** leading (Overseer), streaming, syncing, waiting, or error. */
  replication_state: string
  applied_seq: number
  /** Changes behind the Overseer (replicas only, when known). */
  lag: number | null
  /** How far behind in time, in ms: the age of the oldest change not yet applied (2.3.3+). */
  lag_ms?: number | null
  /** replication.slicing on this hex, and how many of the 64 slices it keeps. */
  slicing?: boolean
  slices_held?: number
  /** The HexDB version the hex runs. */
  version?: string
  /** Where it runs (`identity.region`, or the cloud's region code such as `iad`); empty when unknown. */
  region?: string
}

/** The newest HexDB release, from the hex's last check (updates.check). */
export interface ReleaseCheck {
  latest: string | null
  url: string | null
  checked: number | null
  error: string | null
  enabled: boolean
  /** A hosted lattice, which can update its hexes from the admin UI. */
  hosted: boolean
}

/** A rolling update of a hosted lattice, as the Overseer running it reports. */
export interface Rollout {
  state: "running" | "done" | "failed"
  target: string
  started_by: string
  started: number
  finished: number | null
  steps: { hex: string; id: string; from: string; state: "waiting" | "updating" | "waiting for an operator" | "handing over" | "done" | "failed"; method?: string; command?: string }[]
  error: string | null
}

export interface Updates {
  running: string
  release: ReleaseCheck
  hosted: boolean
  /** What the hosting service would install (hosted lattices). */
  offer: { version: string; image?: string } | { error: string } | null
  /** The release a rollout would install. */
  target?: string | null
  /** How each hex would be moved (from the Overseer). */
  plan?: { hex: string; version: string; needs_update: boolean; method: "hosted" | "fly" | "binary" | "manual"; runs_as: string; command?: string | null }[] | null
  rollout: Rollout | null
}

export interface ReplicationStatus {
  state: string
  source_id: string | null
  source_name: string | null
  applied_seq: number
  source_seq: number
  synced_documents: number
  last_sync: string | null
  last_error: string | null
  lag?: number
  /** This replica's lag in time, in ms (2.3.3+; streaming only). */
  lag_ms?: number | null
  /** Set while a newly elected Overseer collects slices from the replicas. */
  rebuilding?: string | null
  /** While rebuilding: unreachable hexes holding slices no reachable hex has. */
  waiting_for?: string[]
}

export interface CrashReport {
  detected_at: number
  previous_started_at: number
  previous_pid: number
  previous_version: string
  panic: { at: number; message: string; location: string; thread: string } | null
  exit: string | null
  supervisor_restarts: number | null
  recovery_ms: number
}

export interface Status {
  restarts?: { unclean_shutdowns: number; last: CrashReport | null; recent: CrashReport[]; panics_since_start: number
    supervised: boolean
    task_restarts: number
    tasks: { name: string; restarts: number; last_panic: string | null; last_panic_at: number | null; running: boolean }[]
  }
  id: string
  name: string
  start_datetime: string
  uptime_seconds: number
  version: string
  status: string
  hex_type: string
  ram_mb: number
  disk_mb: number
  vertices: VertexStatus[]
  metrics: {
    total_document_count: number
    documents_in_ram: number
    documents_on_disk: number
    avg_document_size_bytes: number
    max_document_size_bytes: number
    min_document_size_bytes: number
    total_size_bytes: number
    tessellations: TessellationMetrics[]
  }
  storage: {
    ram_budget_bytes: number
    memory_bytes: number
    memory_entries: number
    unflushed_entries: number
    unflushed_bytes: number
    disk_bytes: number
    sstable_files: number
    next_sequence: number
    /** Malware scanning; null when it's off (files.scan.enabled = false). */
    scan?: ScanStatus | null
    /** Set when deletes can't be undone (storage.trash_days or files.trash_days is 0). */
    trash_warning?: string | null
  }
  operations: { reads_total: number; writes_total: number; queries_total: number }
  updates?: ReleaseCheck
  network: {
    api_endpoint: string
    discovery_endpoint: string
    lattice: { name: string; hexes: LatticeHex[]; /** Distinct regions of its active hexes. */ regions?: string[] }
  }
  replication: ReplicationStatus
}

export interface LogRecord {
  seq: number
  timestamp: string
  level: "ERROR" | "WARN" | "INFO" | "DEBUG" | "TRACE"
  target: string
  message: string
  fields?: Record<string, string>
}

export interface LogQuery {
  level?: string
  after?: number
  before?: number
  q?: string
  target?: string
  limit?: number
}

export interface LogPage {
  records: LogRecord[]
  last_seq: number
  capacity: number
}

export interface PluginStatus {
  id: string
  name: string
  type: string
  version: string
  description: string
  runtime: "process" | "webhook" | "builtin" | ""
  path: string
  state: "running" | "standby" | "disabled" | "invalid" | "error"
  delivered: number
  last_seq: number
  skipped: number
  restarts: number
  last_error: string | null
  started_at: string | null
  /** A process plugin that runs in the sandbox. */
  sandboxed: boolean
}

export interface MetricsSample {
  timestamp: string
  documents: Record<string, number>
  memory_bytes: number
  disk_bytes: number
  unflushed_entries: number
  reads_total: number
  writes_total: number
  queries_total: number
}

export interface Tessellation {
  name: string
  kind: string
  created: string | null
  document_count?: number
  /** Names of the tessellation's secondary indexes. */
  indexes: string[]
  /** The current schema version (null: schemaless). */
  schema_version?: number | null
  /** A schema version is saved, waiting to be applied. */
  schema_pending?: boolean
  /** GET /tessellations/{name}: its parent links (fields holding a parent's ID). */
  links?: { field: string; tessellation: string; on_delete: OnDelete }[]
  /** GET /tessellations/{name}: the links pointing at it. */
  children?: { tessellation: string; field: string; on_delete: OnDelete }[]
  /** GET /tessellations/{name}: present when uploads here wait for review. */
  approvals?: { enabled: boolean; required: number; reviewers: number }
}

/** An AI review of the audit trail (GET /security/reviews). */
export interface SecurityReview {
  id: string
  trigger: string
  started: number
  finished: number
  window_from: number
  window_to: number
  severity: "none" | "low" | "medium" | "high" | "error"
  summary: string
  findings: { title: string; severity: string; evidence: string; recommendation: string }[]
  events: number
  model: string
  tokens: number
  hex: string
  emailed_to: string[]
  email_error?: string
  /** What each alert channel did with it (absent on reviews made before 2.5). */
  alerts?: AlertDelivery[]
  error?: string
}

/** What one alert channel did. */
export interface AlertDelivery {
  channel: "pagerduty" | "sms" | "chat" | "webhook"
  ok: boolean
  error?: string
}

export interface SecurityReviews {
  enabled: boolean
  interval_hours: number
  email: boolean
  /** The alert channels set up. */
  alert_channels: string[]
  ai: boolean
  next_due: number | null
  reviews: SecurityReview[]
}

/** An IP blocklist entry (GET /blocklist). */
export interface BlockEntry {
  id: string
  address: string
  note?: string
  created_by: string
  created_at: number
  /** Epoch milliseconds when it stops applying; none: until removed. */
  expires_at?: number
}

/** What happens to a document when its parent is deleted. */
export type OnDelete = "cascade" | "restrict" | "detach"

/** What a delete by filter or folder did, or (dry run) would do. */
export interface DeleteSummary {
  /** The delete batch, to restore it (none for a dry run). */
  batch?: string
  dry_run: boolean
  matched: number
  /** Documents and files that go, matches and cascade. */
  total: number
  deleted: Record<string, number>
  detached: Record<string, number>
  /** Dry runs: restricting children that would refuse the delete. */
  blocked?: Record<string, { count: number; ids: string[] }>
  sample?: string[]
}

/** One delete in the history (GET /deletes). */
export interface DeleteBatch {
  batch: string
  time: number
  at: string
  by: string
  /** delete, filter, transaction or folder. */
  kind: string
  tessellation: string
  filter?: unknown
  counts: Record<string, number>
  documents: number
  files: { tessellation: string; id: string }[]
  detached: { tessellation: string; id: string; field: string; value: unknown }[]
  /** False when the trash was off: nothing to restore. */
  trashed: boolean
  restored_at?: string
  restored_by?: string
  purged_at?: string
  purged_by?: string
  /** GET /deletes/{batch}: documents still in the trash. */
  in_trash?: { tessellation: string; id: string }[]
}

/** What restoring a batch did. */
export interface RestoreSummary {
  batch: string
  restored: Record<string, number>
  skipped: { tessellation: string; id: string }[]
  relinked: number
}

export type IndexKind = "field" | "text" | "vector"

export interface IndexInfo {
  name: string
  kind: IndexKind
  fields: string[]
  unique: boolean
  analyzer?: string
  dimensions?: number
  metric?: "cosine" | "dot"
  quantization?: "none" | "int8"
  source?: string[]
  /** Null for a role that sees only some rows or fields. */
  documents: number | null
  keys: number | null
  ready: boolean
}

export interface NewIndex {
  fields: string[]
  name?: string
  kind?: IndexKind
  unique?: boolean
  analyzer?: string
  dimensions?: number
  metric?: "cosine" | "dot"
  quantization?: "none" | "int8"
  source?: string[]
}

export interface Analyzer {
  name: string
  description: string
  pipeline: string
  builtin: boolean
}

export interface IndexSuggestion {
  action: "create_index" | "drop_index"
  index?: NewIndex & { name: string }
  name?: string
  impact: "high" | "medium" | "low"
  reason: string
  source: "rules" | "ai"
}

export interface QueryShape {
  shape: { equality: string[]; range: string[]; other: string[]; text: boolean; sort: string[] }
  count: number
  avg_scanned: number
  avg_returned: number
  avg_ms: number
  indexes_used: string[]
}

export interface Advice {
  tessellation: string
  documents: number
  queries_observed: number
  suggestions: IndexSuggestion[]
  ai: null | { available: boolean; model?: string; error?: string; suggestions?: IndexSuggestion[] }
  shapes: QueryShape[]
}

export interface SchemaVersion {
  version: number
  created: number
  fields: Record<string, Record<string, unknown>>
  additional_fields: boolean
  migration?: Record<string, unknown>[]
  created_by_login?: string
  /** Set on a rollback: the version whose fields this one restores. */
  restores?: number
}

export interface SchemaMigration {
  version: number
  state: "running" | "done" | "failed"
  migrated: number
  unchanged: number
  failed: number
  errors: { id: string; version: number; problems: { field: string; message: string }[] }[]
  started: number
  finished: number | null
}

/** A next version saved to apply later. */
export interface PendingSchema {
  schema: { fields: Record<string, Record<string, unknown>>; additional_fields?: boolean; migration?: Record<string, unknown>[] }
  /** The current version when it was saved (0: none). */
  based_on: number
  saved: number
  saved_by_login?: string
  /** The number it would get now; null when it no longer fits (see `error`). */
  version: number | null
  error: string | null
}

export interface Schemas {
  tessellation: string
  current: number | null
  versions: SchemaVersion[]
  pending: PendingSchema | null
  migration: SchemaMigration | null
}

/** A first schema read from a tessellation's documents (GET .../schemas/infer). */
export interface InferredSchema {
  fields: Record<string, Record<string, unknown>>
  additional_fields: boolean
  /** Documents read (up to 1,000). */
  sampled: number
  /** How many of them have each field (not null). */
  present: Record<string, number>
}

export interface SchemaCheck {
  compatible: boolean
  error?: string
  version?: number
  checked?: number
  would_not_fit?: number
  errors?: { id: string; problems: { field: string; message: string }[] }[]
}

export interface Setting {
  key: string
  kind: "integer" | "boolean"
  min: number
  max: number
  unit: string
  live: boolean
  description: string
  value: number | boolean
  saved: number | boolean | null
  default: number | boolean
  restart_required: boolean
}

/** A setting of the lattice configuration (see GET /config). */
export interface ConfigDef {
  key: string
  kind:
    | { type: "text" | "url" | "origins" | "clamav_address" | "secret" | "boolean" }
    | { type: "integer"; min: number; max: number }
    | { type: "choice" | "set"; choices: string[] }
  description: string
  default: unknown
  secret: boolean
}

/** What GET /config shows of a secret: never its value. */
export interface SecretInfo {
  set: true
  fingerprint: string
  updated: number
  updated_by: string
}

export interface ConfigHexState {
  name: string
  id: string
  role: string
  status: string
  is_self: boolean
  config: { version: number; sha256: string; state: string; error?: string | null; rejected_version?: number | null }
}

export interface LatticeConfig {
  version: number
  sha256: string
  valid: boolean
  problem: string | null
  time: number
  author: string
  comment: string
  lattice: Record<string, unknown>
  schema: ConfigDef[]
  hexes: ConfigHexState[]
  changes?: { version: number; changed: string[]; cleared: string[]; secrets_set: string[]; secrets_cleared: string[] }
}

export interface ConfigVersionSummary {
  version: number
  parent?: number
  time?: number
  author?: string
  comment?: string
  rollback_of?: number | null
  sha256: string
  valid: boolean
  problem?: string | null
  diff?: { changed: string[]; removed: string[] }
}

export interface AiUsage {
  month: string
  input_tokens: number
  output_tokens: number
  total_tokens: number
  calls: number
  failures: number
  budget: number
  remaining: number | null
  features: Record<string, { input_tokens?: number; output_tokens?: number; calls?: number; failures?: number }>
}

export interface AiStatus {
  ai: { configured: boolean; provider?: string; model?: string; base_url?: string; problem?: string }
  usage: AiUsage
}

export interface AiTestResult {
  ok: boolean
  provider?: string
  model?: string
  reply?: string
  input_tokens?: number
  output_tokens?: number
  millis?: number
  error?: string
}

export interface AiEstimate {
  send: string[]
  frames: number
  tessellations: {
    tessellation: string
    files: number
    tagging: { untagged: number; tokens_for_untagged: number; tokens_per_file: number }
    video_thumbnails: { videos: number; without_ai_thumbnail: number; tokens_for_those: number; tokens_per_video: number }
  }[]
}

export interface SettingsResponse {
  settings: Setting[]
  restart_required: boolean
  config_file: string | null
  config: Record<string, unknown>
  disk_used_bytes: number
}

export interface JoinInfo {
  lattice_name: string
  seeds: string[]
  tls: boolean
  secret_setting: string
  hexdb_toml: string
  hexdb_local_toml: string
  notes: string[]
}

export interface QueueConfig {
  name: string
  description?: string
  visibility_seconds: number
  max_receives: number
  dead_letter?: string | null
  retention_hours: number
  created?: number
  created_by?: string
}

/** A message leased by receive: acknowledge or release it with its receipt before the lease runs out. */
export interface QueueMessage {
  id: string
  receipt: string
  body: unknown
  receives: number
  sent_at: number
}

export interface QueueStats {
  queue: QueueConfig
  ready: number
  in_flight: number
  delayed: number
  oldest_sent_at: number | null
}

export interface StreamSource {
  tessellation: string
  filter?: Record<string, unknown>
  ops?: string[]
}

export interface StreamDestination {
  kind?: "webhook"
  url: string
  headers?: Record<string, string>
  batch_size?: number
}

export interface StreamConfig {
  name: string
  description: string
  retention_hours: number
  sources: StreamSource[]
  destinations: StreamDestination[]
  created?: number
  created_by?: string
}

export interface StreamDetail {
  stream: StreamConfig
  sources: { delivered: number; last_error: string | null }[]
  destinations: { delivered: number; last_error: string | null }[]
  groups: { group: string; offset: string | null; updated: number; pending: number }[]
}

export interface StreamMessage {
  offset: string
  time: number
  payload: unknown
  key?: string | null
  headers?: Record<string, string>
  published_by?: string
}

export interface FunctionParam {
  name: string
  type: string
  required?: boolean
  default?: unknown
  description?: string
}

export interface FunctionDef {
  name: string
  description: string
  kind: "query" | "aggregate" | "transaction" | "script"
  params: FunctionParam[]
  tessellation?: string
  body?: unknown
  runtime?: "python" | "typescript" | "javascript"
  code?: string
  timeout_seconds: number
  created_by?: string
  updated?: number
}

export interface Schedule {
  name: string
  function: string
  params: Record<string, unknown>
  every_seconds?: number
  cron?: string
  enabled: boolean
  run_as_login?: string
  next_run?: number
  last_run?: number
  last_status?: string
  last_error?: string | null
  last_duration_ms?: number
  runs?: number
}

/** A document as returned by the API: its fields plus `id` and `_expires_at`. */
export type ApiDocument = { id: string; _expires_at?: string } & Record<string, unknown>

export interface DocumentPage {
  documents: ApiDocument[]
  total: number
  next: string | null
  /** How the query ran (see `planLabel`). */
  plan?: DocumentPlan
}

export interface SortKey {
  field: string
  descending?: boolean
}

export interface DocumentQuery {
  filter?: unknown
  sort?: SortKey[] | string
  limit?: number
  offset?: number
  /** Field paths to return. */
  fields?: string[]
  /** false skips counting every match. */
  total?: boolean
}

/** A file in a files tessellation: its document. */
export interface FileDoc {
  id: string
  name: string
  path: string
  size: number
  content_type: string
  sha256: string
  version: number
  versions?: FileVersion[]
  created_at?: string
  modified_at?: string
  uploaded_at?: string
  uploaded_by?: string
  tags?: string[]
  description?: string
  thumbnail?: { chunk: string; width: number; height: number; content_type: string; chosen_by?: "ai"; frame?: number; of?: number }
  /** AI tags and description (see the lattice configuration's ai.tagging settings). */
  ai?: { status: "done" | "failed" | "skipped"; tags?: string[]; description?: string; model?: string; input_tokens?: number; output_tokens?: number; error?: string; at?: string }
  meta?: Record<string, unknown>
  extract?: { status: "pending" | "done"; version?: number; extractors?: string[]; errors?: string[]; at?: string }
  /** The malware scan before it was stored (none if scanning was off). */
  scan?: ScanReport
  /** Trashed files only. */
  trashed_at?: string
  trashed_by?: string
  _expires_at?: string
  [field: string]: unknown
}

export interface FileVersion {
  version: number
  size: number
  content_type: string
  sha256: string
  modified_at?: string
  uploaded_at?: string
  uploaded_by?: string
}

export interface UploadSession {
  id: string
  path: string
  offset: number
  size: number | null
  expires_at: string | null
}

/** Uploads at least this large use a resumable session, in parts of `UPLOAD_PART` bytes. */
export const RESUMABLE_FROM = 16 * 1024 * 1024
export const UPLOAD_PART = 8 * 1024 * 1024

/** Path of a file's content (or `kind` = thumbnail) for <img>/<audio>/<video> and links. */
export function fileUrl(tess: string, id: string, kind: "content" | "thumbnail" = "content", query = ""): string {
  return `/${enc(tess)}/${enc(id)}/${kind}${query}`
}

/** Encode a folder path plus file name for /_files/ URLs, keeping the slashes. */
export function filePathUrl(folder: string, name: string): string {
  return `${folder}${name}`.split("/").filter(Boolean).map(enc).join("/")
}

/** PUT bytes with upload progress (fetch can't report it). */
function putWithProgress(url: string, method: string, body: Blob, onProgress: (sent: number) => void, headers: Record<string, string> = {}): Promise<unknown> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest()
    xhr.open(method, url)
    for (const [k, v] of Object.entries(headers)) xhr.setRequestHeader(k, v)
    xhr.upload.onprogress = (e) => onProgress(e.loaded)
    xhr.onerror = () => reject(new ApiError(0, "unreachable", "The upload was interrupted."))
    xhr.onload = () => {
      let json: unknown = undefined
      try {
        json = xhr.responseText ? JSON.parse(xhr.responseText) : undefined
      } catch {
        // not JSON
      }
      if (xhr.status >= 200 && xhr.status < 300) resolve(json)
      else {
        const error = (json as { error?: { code?: string; message?: string } } | undefined)?.error
        if (xhr.status === 401) window.dispatchEvent(new Event(UNAUTHORIZED_EVENT))
        reject(new ApiError(xhr.status, error?.code ?? "error", error?.message ?? xhr.statusText))
      }
    }
    xhr.send(body)
  })
}

/**
 * Upload one file to `folder` (e.g. "/photos/2024/"). Small files go in one
 * request; large ones in resumable parts. `onProgress` gets bytes sent.
 */
// ---------------------------------------------------------------------------
// File approvals (/approvals)
// ---------------------------------------------------------------------------

export type SubmissionStatus = "pending" | "approved" | "declined" | "withdrawn" | "rolled_back"

export interface ApprovalThread {
  id: string
  by: string
  at: string
  body: string
  resolved: boolean
  resolved_by?: string | null
  resolved_at?: string | null
  replies: { by: string; at: string; body: string }[]
}

/** An upload waiting for approval, or one that was decided. */
export interface Submission {
  id: string
  status: SubmissionStatus
  tessellation: string
  path: string
  name: string
  /** The live file it would change (or the ID reserved for a new one). */
  file_id: string
  /** The version it would replace (null: a new file). */
  base_version: number | null
  live_version?: number
  size: number
  content_type: string
  sha256: string
  scan?: ScanReport | null
  uploaded_at: string
  uploaded_by: string
  reviewers: { login: string; email: string }[]
  required: number
  decisions: { by: string; decision: "approve" | "decline"; at: string; note?: string | null }[]
  threads: ApprovalThread[]
  approvals: number
  open_threads: number
  /** Why a pending submission isn't live yet. */
  waiting_on?: string | null
  decided_at?: string
  withdrawn_by?: string
  rolled_back_by?: string
  rolled_back_at?: string
}

export interface ApprovalRules {
  default: { reviewers: string[]; required: number }
  tessellations: Record<string, { enabled: boolean; reviewers?: string[]; required?: number }>
}

/** True for an upload's answer that is a submission (202: held for approval). */
export function isSubmission(value: unknown): value is Submission {
  const v = value as Partial<Submission> | null
  return !!v && typeof v === "object" && Array.isArray(v.reviewers) && typeof v.required === "number" && typeof v.status === "string"
}

/** A submission's content (its participants only). */
export function submissionContentUrl(id: string, download = false): string {
  return `/approvals/${enc(id)}/content${download ? "?download=true" : ""}`
}

/** Announced after a review action, so the navigation's count refreshes. */
export const REVIEWS_CHANGED_EVENT = "hexdb:reviews-changed"

export async function uploadFile(tess: string, folder: string, file: File, onProgress: (sent: number) => void): Promise<FileDoc | Submission> {
  const modified = new Date(file.lastModified || Date.now()).toISOString()
  if (file.size < RESUMABLE_FROM) {
    const url = `/${enc(tess)}/_files/${filePathUrl(folder, file.name)}?modified=${enc(modified)}`
    return (await putWithProgress(url, "PUT", file, onProgress, file.type ? { "Content-Type": file.type } : {})) as FileDoc | Submission
  }
  const session = await request<UploadSession>("POST", `/${enc(tess)}/_uploads`, {
    path: `${folder}${file.name}`,
    size: file.size,
    content_type: file.type || undefined,
    modified,
  })
  let offset = 0
  while (offset < file.size) {
    const end = Math.min(offset + UPLOAD_PART, file.size)
    const start = offset
    // A failed part is retried a few times from where the server says it is.
    for (let attempt = 0; ; attempt++) {
      try {
        await putWithProgress(`/${enc(tess)}/_uploads/${enc(session.id)}?offset=${start}`, "PATCH", file.slice(start, end), (sent) => onProgress(start + sent))
        break
      } catch (e) {
        if (attempt >= 3) throw e
        const status = await request<UploadSession>("GET", `/${enc(tess)}/_uploads/${enc(session.id)}`)
        if (status.offset >= end) break
        await new Promise((r) => setTimeout(r, 1000 * (attempt + 1)))
      }
    }
    offset = end
  }
  return request<FileDoc | Submission>("POST", `/${enc(tess)}/_uploads/${enc(session.id)}/complete`)
}

export interface RoleGrant {
  name: string
  /** The tessellations the role applies to ("*" for all). */
  tessellations: string[]
}

export interface User {
  id: string
  login: string
  email_address: string
  roles: RoleGrant[]
  created: number
  last_login: number
  is_locked: boolean
  use_mfa: boolean
  last_password_change: number
  password_expiration: number
  /** The next sign-in must choose a new password (the current one works once). */
  password_change_required: boolean
  /** Values role filters can refer to: {"$user": "attributes.region"}. */
  attributes?: Record<string, unknown>
  /** Upload quotas (null: the lattice's defaults; 0: no limit). */
  quota_mb?: number | null
  quota_files?: number | null
}

/** `GET /auth/quota`: your upload quota and what you use of it. */
export interface QuotaView {
  limit_bytes: number | null
  limit_files: number | null
  used_bytes: number
  used_files: number
}

/** A role's row filter and hidden fields on one tessellation ("*" for all). */
export interface Restriction {
  filter?: Record<string, unknown>
  hide?: string[]
  /** Fields shown masked, e.g. `{ "card": { "show_last": 4 } }` reads as `************1234`. */
  mask?: Record<string, { show_first?: number; show_last?: number }>
  folders?: string[]
}

export interface Role {
  id: string
  name: string
  description: string
  permissions: Action[]
  restrictions?: Record<string, Restriction>
  /** Built-in roles can't be changed or deleted. */
  builtin: boolean
}

export interface PermissionInfo {
  name: Action
  description: string
  /** Applies to the granted tessellations only. */
  scoped: boolean
}

export interface RoleInput {
  name?: string
  description?: string
  permissions?: Action[]
  restrictions?: Record<string, Restriction>
}

/** Point-in-time restore's shipping, as the Overseer reports it. */
/** One access log entry (GET /audit/access). */
export interface AccessEntry {
  time: number
  login: string
  auth: string
  /** The API key's name and ID, for `api_key`. */
  key?: string
  key_id?: string
  outcome: "ok" | "failed"
  reason: "sign_in" | "new_address"
  error?: string
  ip: string
  location?: { country: string; country_name?: string; region?: string; city?: string; latitude?: number; longitude?: number; asn?: number; org?: string } | null
  user_agent?: string
  browser?: string
  browser_version?: string
  os?: string
  os_version?: string
  device?: string
  accept_language?: string
  origin?: string
  client?: Record<string, unknown>
  hex?: string
}

/** The audit trail's write-once archive (GET /audit/archive). */
export interface AuditArchive {
  enabled: boolean
  provider?: string
  endpoint?: string
  bucket?: string
  prefix?: string
  this_hex_ships?: boolean
  status?: { last_shipped?: number | null; last_error?: string | null; failing_since?: number | null; object_lock?: string | null }
}

/** This hex's restore drill (GET /backups/drill). */
export interface BackupDrill {
  last: { at: number; backup: string; outcome: "ok" | "failed" | "skipped"; reason: string | null; report: unknown } | null
  last_ok: number | null
  skipped_in_row: number
  history: { at: number; backup: string; outcome: "ok" | "failed" | "skipped"; reason: string | null; report: unknown } | null
  history_last_ok: number | null
  history_enabled: boolean
  /** This hex is the one that runs the lattice's history drill. */
  history_here: boolean
  running: boolean
  every_days: number
  next: number | null
}

/** A hex that could form a new partition (stage 4). */
export interface PartitionCandidate {
  id: string
  name: string
  /** Its `partitioning.join_as` label ("" when it has none). */
  join_as: string
  role: string
  version: string
  region: string
  ram_mb: number
  disk_mb: number
}

/** A slice moving (or moved) between partitions (stage 4). */
export interface SliceMove {
  id: string
  slice: number
  from: number
  to: number
  state: "copying" | "fenced" | "flipped" | "done" | "aborting" | "aborted"
  started_ms: number
  updated_ms: number
  error?: string
  abort_requested: boolean
}

/** The partition map and the hexes waiting to form a partition (GET /status/partitions). */
export interface Partitions {
  enabled: boolean
  epoch: number
  partitions: { id: number; slices: number[]; hexes: string[] }[]
  this_hex: number | null
  names: Record<string, string>
  candidates: PartitionCandidate[]
  last_cut_ms: number | null
  cut_interval_ms: number
  /** The last 20 slice moves, newest first. */
  moves: SliceMove[]
  rebalancing: { paused: boolean; draining: number[]; halted?: boolean } | null
}

export interface ContinuousBackups {
  enabled: boolean
  endpoint?: string
  bucket?: string
  prefix?: string
  retention_days?: number
  last_pass?: number | null
  oldest_restorable?: number | null
  /** The latest moment a restore can prove it holds. */
  latest_restorable?: number | null
  last_base?: { sequence: number; created: number } | null
  last_error?: { at: number; message: string } | null
  failing_since?: number | null
  /** Why this hex doesn't ship right now (null: it ships). */
  waiting?: string | null
  /** The pass running now: when it started and its step (base backup, file content, changes, retention). */
  in_progress?: { since: number; step: string } | null
  /** A split lattice: the cuts a restore goes back to (taken by partition 0's Overseer). */
  cuts?: { last: number | null; interval_ms: number; taken_here: boolean }
}

export interface NewUser {
  login: string
  password: string
  email_address: string
  roles: RoleGrant[]
  attributes?: Record<string, unknown>
  quota_mb?: number | null
  quota_files?: number | null
  password_change_required?: boolean
}

export type UserChanges = Partial<{
  login: string
  password: string
  password_change_required: boolean
  email_address: string
  roles: RoleGrant[]
  is_locked: boolean
  use_mfa: boolean
  attributes: Record<string, unknown>
  quota_mb: number | null
  quota_files: number | null
}>

export interface Trigger {
  name: string
  description: string
  tessellation: string
  events: ("insert" | "update" | "delete")[]
  timing: "before" | "after"
  function: string
  filter?: Record<string, unknown>
  enabled: boolean
  run_as_login?: string
  updated?: number
  status?: { runs: number; failures: number; rejected: number; last_run: number | null; last_error: string | null; last_ms: number }
}

export interface SqlRequest {
  sql: string
  /** Values for `?` or `$1` placeholders, in order. */
  params?: unknown[]
  page_size?: number
  cursor?: string
  /** DELETE: only say what would go. */
  dry_run?: boolean
  /** DELETE: refuse unless exactly this many documents and files would go. */
  expect?: number
}

export interface SqlColumn {
  name: string
  /** Inferred from the page's values: boolean, integer, number, string, json or null. */
  type: string
  nullable?: boolean
  source?: "id" | "schema" | "sample"
}

/** One operator of a query plan (EXPLAIN). */
export interface PlanNode {
  op: string
  detail?: string
  /** Rows the planner expected: what the indexes leave to read, or every document. */
  estimated_rows?: number
  /** Rows it produced, summed over loops (absent when the statement didn't run). */
  rows?: number
  /** Time in it and below it, in milliseconds. */
  millis?: number
  /** Times it ran (absent: once). */
  loops?: number
  indexes?: string[]
  /** Documents a read looked at. */
  documents_read?: number
  children?: PlanNode[]
}

/** A query shape and what it has cost this hex (GET /queries/shapes). */
export interface QueryShape {
  tessellation: string
  description: string
  count: number
  total_millis: number
  avg_millis: number
  max_millis: number
  avg_scanned: number
  avg_returned: number
  indexes: string[]
  last_seen: number
}

export interface SqlResult {
  columns: SqlColumn[]
  rows: unknown[][]
  /** A cursor for the next page, or null on the last one. */
  next: string | null
  /** The filter, sort and aggregation the statement was translated into. */
  translated: Record<string, unknown>
  /** DELETE: documents of the table that went (0 for a dry run). */
  rows_affected?: number
  /** DELETE: the delete's summary (its batch, to restore it, and the cascade). */
  delete?: { batch?: string; dry_run: boolean; matched: number; total: number; deleted: Record<string, number> }
  /** EXPLAIN: the operator tree (with actual rows and times after EXPLAIN ANALYZE). */
  plan?: PlanNode
  /** EXPLAIN: true when the statement ran (EXPLAIN ANALYZE). */
  analyze?: boolean
}

// ---------------------------------------------------------------------------
// Endpoints
// ---------------------------------------------------------------------------

/** A few details about this browser for the access log: no fingerprinting. */
function clientInfo(): Record<string, unknown> {
  try {
    return {
      time_zone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      screen: `${window.screen.width}x${window.screen.height}`,
      pixel_ratio: window.devicePixelRatio,
      languages: navigator.languages.slice(0, 5).join(", "),
      cookies: navigator.cookieEnabled,
    }
  } catch {
    return {}
  }
}

/** An integration connection, as the management API shows it: never its credential. */
export interface IntegrationConnection {
  id: string
  provider: "slack" | "hubspot"
  account_id: string
  name: string
  owner: string
  principal_user_id: string
  /** Write-only: set to create or rotate, omitted otherwise. */
  credential?: string
  /** A fingerprint of the credential, to tell rotations apart. */
  credential_ref?: string | null
  destination_tessellations: string[]
  allowed_destinations: string[]
  enabled: boolean
  revision?: number
  checkpoint_namespace?: string
  created?: number
  updated?: number
}

export interface NotificationRule {
  id: string
  name: string
  connection_id: string
  event: "document.created"
  tessellations: string[]
  filter: unknown
  fields: string[]
  destination: string
  link: boolean
  enabled: boolean
  revision?: number
  created?: number
  updated?: number
}

export interface ImportJob {
  id: string
  name: string
  source_connection_id: string
  fields: string[]
  rename?: Record<string, string>
  reconcile_hours: number
  destination_tessellation: string
  schedule: string
  enabled: boolean
  revision?: number
  created?: number
  updated?: number
}

export type DeliveryState = "pending" | "retry" | "sending" | "paused" | "outcome_unknown" | "dead_letter" | "delivered" | "skipped" | "discarded"

/** A delivery without its captured fields. */
export interface DeliverySummary {
  id: string
  event_id: string
  partition: number
  source_tessellation: string
  operation: string
  event_created: number
  rule_id: string
  rule_revision: number
  connection_id: string
  connection_revision: number
  destination: string
  state: DeliveryState
  attempts: number
  next_attempt_ms: number | null
  last_error_code: string | null
  last_attempt_ms: number | null
  receipt: string | null
  created: number
  updated: number
  /** What an operator can do about it. */
  recovery: string | null
}

export interface DeliveryStatus {
  partition: number
  control: {
    hold: { reason: string; since: number } | null
    overflow: { since: number; missed: number } | null
    updated: number
  }
  outbox: number
  active: number
  finished: number
  max_backlog: number
  capturing: { tessellation: string; rules: { rule_id: string; revision: number }[] }[]
  activated_seq: number
  adapters: string[]
  by_state: Partial<Record<DeliveryState, number>>
}

export interface DeliveryAttempt {
  id: string
  attempt: number
  outcome: { outcome: "delivered" | "retry" | "outcome_unknown" | "dead_letter" | string; error_code?: string; retry_after_ms?: number; receipt?: string | null }
  rule_revision: number
  at: number
  actor: string
}

export interface ImportCounts {
  created: number
  updated: number
  unchanged: number
  stale: number
  rejected: number
  archived: number
  merged: number
}

export interface ImportStatus {
  job_id: string
  phase: "backfill" | "live" | "reconcile" | "reconcile_archived" | null
  running: boolean
  backfill_done: boolean
  counts: ImportCounts
  last_run: string | null
  last_counts: ImportCounts
  last_success: number | null
  last_reconciled: number | null
  lag_ms: number | null
  last_error: string | null
  last_error_at: number | null
  recovery: string | null
  incomplete: boolean
  next_run: number
  rejected: { source_id: string; code: string; run: string; at: number }[]
}

export interface ConnectionTest {
  ok: boolean
  code: string | null
  recovery: string | null
}

export type McpAuth = "none" | "bearer" | "basic" | "client_credentials" | "oauth"

/** An external MCP server HexDB knows. */
export interface McpProvider {
  id: string
  name: string
  endpoint: string
  requires_endpoint?: boolean
  auth: McpAuth[]
  docs: string
  /** All its connections may read, when there is no choice (GitHub: one repository). */
  only_resources?: string[]
}

/** A connection to an external MCP server. Its credentials are separate and never shown. */
export interface McpConnection {
  id: string
  provider: string
  label: string
  endpoint: string
  auth: McpAuth
  roles: string[]
  /** What it may read, for providers whose operations name something (GitHub: owner/name). */
  resources?: string[]
  /** The operations an administrator approved, as they were then. */
  operations?: McpApproval[]
  calls_per_day?: number
  enabled: boolean
  revision: number
  created: number
  updated: number
  last_test: { at: number; ok: boolean; code: string | null } | null
}

export interface McpApproval {
  id: string
  fingerprint: string
  /** For a custom server's tool: what may go out, and what may come back. */
  policy?: McpPolicy
}

export interface McpPolicy {
  argument: string
  values: string[]
  fields: string[]
}

/** What HexDB can read through a provider, next to what its server offers now. */
export interface McpDiscovery extends ConnectionTest {
  operations: {
    id: string
    title: string
    tool: string
    state: "new" | "approved" | "changed" | "missing" | "incompatible"
    fingerprint: string | null
    says_read_only: boolean | null
    /** A custom server's tool: its one text argument, or null when it takes something else. */
    argument?: string | null
  }[]
  other_tools?: number
  complete?: boolean
}

export interface McpConnectionChange {
  revision: number
  label?: string
  endpoint?: string
  roles?: string[]
  resources?: string[]
  operations?: McpApproval[]
  calls_per_day?: number
  enabled?: boolean
}

export interface NewMcpConnection {
  id: string
  provider: string
  label: string
  endpoint?: string
  auth: McpAuth
  roles: string[]
  resources?: string[]
}

/** A stored credential, as far as anyone may see it. */
export interface McpCredential {
  shared: boolean
  user_id: string | null
  kind: McpAuth
  version: number
  state: "connected" | "reconnect_needed"
  updated: number
}

/** A credential to store: sent once, never returned. */
export interface NewMcpCredential {
  kind: McpAuth
  shared: boolean
  token?: string
  client_id?: string
  client_secret?: string
}

export interface McpTest extends ConnectionTest {
  protocol_version?: string
  tools?: number
  elapsed_ms: number
}

export interface ConnectionGrants {
  principal: { id: string; login: string } | null
  available: boolean
  allowed_destinations?: string[]
  tessellations: { tessellation: string; read: boolean; write: boolean; row_filter: boolean; protected_fields: boolean; import_destination: boolean }[]
}

export interface RulePreview {
  decision: "send" | "no_match" | "paused" | "refused"
  message?: { text: string; unfurl_links: boolean; unfurl_media: boolean }
  reason?: string
  code?: string
}

export interface ImportPreview {
  documents: { id: string; source_id: string; modified: number; fields: Record<string, unknown> }[]
  api_version: string
}

export const api = {
  integrationConnections: () => request<{ connections: IntegrationConnection[] }>("GET", "/integrations/connections").then((r) => r.connections),
  createIntegrationConnection: (c: IntegrationConnection) => request<IntegrationConnection>("POST", "/integrations/connections", c),
  updateIntegrationConnection: (c: IntegrationConnection) => request<IntegrationConnection>("PUT", `/integrations/connections/${enc(c.id)}`, c),
  deleteIntegrationConnection: (id: string) => request<void>("DELETE", `/integrations/connections/${enc(id)}`),
  testIntegrationConnection: (id: string) => request<ConnectionTest>("POST", `/integrations/connections/${enc(id)}/test`),
  integrationConnectionGrants: (id: string) => request<ConnectionGrants>("GET", `/integrations/connections/${enc(id)}/grants`),
  mcpProviders: () => request<{ providers: McpProvider[] }>("GET", "/integrations/mcp/providers").then((r) => r.providers),
  mcpConnections: () => request<{ connections: McpConnection[] }>("GET", "/integrations/mcp/connections").then((r) => r.connections),
  createMcpConnection: (c: NewMcpConnection) => request<McpConnection>("POST", "/integrations/mcp/connections", c),
  updateMcpConnection: (id: string, change: McpConnectionChange) => request<McpConnection>("PATCH", `/integrations/mcp/connections/${enc(id)}`, change),
  /** Sign in at a provider as yourself: where to go, then the code it came back with. */
  startMcpSignIn: (id: string) => request<{ authorization_url: string }>("POST", `/integrations/mcp/connections/${enc(id)}/oauth/start`),
  finishMcpSignIn: (id: string, returned: { code: string; state: string; iss?: string }) =>
    request<McpCredential>("POST", `/integrations/mcp/connections/${enc(id)}/oauth/finish`, returned),
  discoverMcp: (id: string) => request<McpDiscovery>("POST", `/integrations/mcp/connections/${enc(id)}/discover`),
  deleteMcpConnection: (id: string) => request<void>("DELETE", `/integrations/mcp/connections/${enc(id)}`),
  testMcpConnection: (id: string) => request<McpTest>("POST", `/integrations/mcp/connections/${enc(id)}/test`),
  mcpCredentials: (id: string) => request<{ credentials: McpCredential[] }>("GET", `/integrations/mcp/connections/${enc(id)}/credential`).then((r) => r.credentials),
  putMcpCredential: (id: string, credential: NewMcpCredential) => request<McpCredential>("PUT", `/integrations/mcp/connections/${enc(id)}/credential`, credential),
  deleteMcpCredential: (id: string, shared: boolean) => request<void>("DELETE", `/integrations/mcp/connections/${enc(id)}/credential?shared=${shared}`),
  notificationRules: () => request<{ rules: NotificationRule[] }>("GET", "/integrations/rules").then((r) => r.rules),
  createNotificationRule: (r: NotificationRule) => request<NotificationRule>("POST", "/integrations/rules", r),
  updateNotificationRule: (r: NotificationRule) => request<NotificationRule>("PUT", `/integrations/rules/${enc(r.id)}`, r),
  deleteNotificationRule: (id: string) => request<void>("DELETE", `/integrations/rules/${enc(id)}`),
  previewNotificationRule: (id: string, documentId: string) => request<RulePreview>("POST", `/integrations/rules/${enc(id)}/preview`, { document_id: documentId }),
  importJobs: () => request<{ imports: ImportJob[] }>("GET", "/integrations/imports").then((r) => r.imports),
  createImportJob: (j: ImportJob) => request<ImportJob>("POST", "/integrations/imports", j),
  updateImportJob: (j: ImportJob) => request<ImportJob>("PUT", `/integrations/imports/${enc(j.id)}`, j),
  deleteImportJob: (id: string) => request<void>("DELETE", `/integrations/imports/${enc(id)}`),
  previewImport: (id: string) => request<ImportPreview>("POST", `/integrations/imports/${enc(id)}/preview`),
  runImport: (id: string, reconcile = false) => request<ImportStatus>("POST", `/integrations/imports/${enc(id)}/run`, { reconcile }),
  importStatus: (id: string) => request<ImportStatus>("GET", `/integrations/imports/${enc(id)}/status`),
  deliveries: (partition: number, finished = false, after?: string) =>
    request<{ status: DeliveryStatus; deliveries: DeliverySummary[]; next: string | null }>(
      "GET",
      `/integrations/delivery/${partition}?finished=${finished}${after ? `&after=${enc(after)}` : ""}`,
    ),
  deliveryAttempts: (partition: number, id: string) => request<{ attempts: DeliveryAttempt[]; next: string | null }>("GET", `/integrations/delivery/${partition}/${enc(id)}/attempts`),
  deliveryAction: (partition: number, id: string, action: "pause" | "replay" | "discard") => request<DeliverySummary>("POST", `/integrations/delivery/${partition}/${enc(id)}/${action}`),
  reconcileDelivery: (partition: number, body: { action: "release_hold"; restored: "resume" | "mark_unknown"; confirm: true } | { action: "resume_capture"; confirm: true }) =>
    request<unknown>("POST", `/integrations/delivery/${partition}/reconcile`, body),
  me: () => request<Me>("GET", "/auth/me"),
  previewSource: (id: string, operation: string, resource: string) =>
    request<{ preview: SourcePreview }>("POST", "/ai/chat", { mcp_connection_id: id, preview_operation: operation, question: resource }).then((r) => r.preview),
  chatStatus: () => request<ChatStatus>("GET", "/ai/chat"),
  quota: () => request<QuotaView>("GET", "/auth/quota"),
  shares: (all = false) => request<{ shares: ShareLink[] }>("GET", `/shares${all ? "?all=true" : ""}`),
  createShare: (body: { tessellation: string; file_id?: string; folder?: string; expires_in_days?: number; password?: string; max_downloads?: number; note?: string }) =>
    request<ShareLink>("POST", "/shares", body),
  deleteShare: (code: string) => request<void>("DELETE", `/shares/${encodeURIComponent(code)}`),
  quarantine: () => request<{ files: QuarantinedFile[] }>("GET", "/quarantine"),
  blocklist: () => request<{ entries: BlockEntry[] }>("GET", "/blocklist").then((r) => r.entries),
  securityReviews: () => request<SecurityReviews>("GET", "/security/reviews"),
  runSecurityReview: () => request<SecurityReview>("POST", "/security/reviews"),
  testEmail: (to?: string) => request<{ sent_to: string }>("POST", "/security/email-test", to ? { to } : {}),
  testAlert: (channel?: string) => request<{ deliveries: AlertDelivery[] }>("POST", "/security/alert-test", channel ? { channel } : {}),
  addBlock: (input: { address: string; note?: string; expires_in_hours?: number }) => request<BlockEntry>("POST", "/blocklist", input),
  removeBlock: (id: string) => request<void>("DELETE", `/blocklist/${encodeURIComponent(id)}`),
  releaseQuarantined: (id: string) => request<{ document: Record<string, unknown>; created: boolean }>("POST", `/quarantine/${encodeURIComponent(id)}/release`),
  deleteQuarantined: (id: string) => request<void>("DELETE", `/quarantine/${encodeURIComponent(id)}`),
  rescan: () => request<{ rescan: string }>("POST", "/quarantine/rescan"),
  approvals: (filter: { status?: SubmissionStatus; tessellation?: string; waiting?: boolean } = {}) => {
    const q = new URLSearchParams()
    if (filter.status) q.set("status", filter.status)
    if (filter.tessellation) q.set("tessellation", filter.tessellation)
    if (filter.waiting) q.set("waiting", "true")
    const query = q.toString()
    return request<{ submissions: Submission[] }>("GET", `/approvals${query ? `?${query}` : ""}`).then((r) => r.submissions)
  },
  approval: (id: string) => request<Submission>("GET", `/approvals/${enc(id)}`),
  approvalRules: () => request<{ rules: ApprovalRules; email: boolean }>("GET", "/approvals/rules"),
  saveApprovalRules: (rules: ApprovalRules) => request<{ rules: ApprovalRules; email: boolean }>("PUT", "/approvals/rules", rules),
  decideSubmission: (id: string, approve: boolean, note?: string) =>
    request<Submission>("POST", `/approvals/${enc(id)}/${approve ? "approve" : "decline"}`, note ? { note } : {}),
  withdrawSubmission: (id: string) => request<Submission>("POST", `/approvals/${enc(id)}/withdraw`),
  setSubmissionReviewers: (id: string, reviewers: string[]) => request<Submission>("PUT", `/approvals/${enc(id)}/reviewers`, { reviewers }),
  commentOnSubmission: (id: string, body: string, thread?: string) => request<Submission>("POST", `/approvals/${enc(id)}/comments`, thread ? { body, thread } : { body }),
  resolveThread: (id: string, thread: string, resolved: boolean) => request<Submission>("POST", `/approvals/${enc(id)}/threads/${enc(thread)}/${resolved ? "resolve" : "reopen"}`),
  rollbackSubmission: (id: string) => request<Submission>("POST", `/approvals/${enc(id)}/rollback`),
  chat: (question: string, history: { role: "user" | "assistant"; content: string }[]) => request<ChatAnswer>("POST", "/ai/chat", { question, history }),
  chatStream: streamChat,
  /** `newPassword`: when the password works once, the one replacing it. */
  login: (login: string, password: string, code?: string, newPassword?: string) =>
    request<{ user: Me; expires_at: number }>("POST", "/auth/login", {
      login,
      password,
      ...(code ? { code } : {}),
      ...(newPassword ? { new_password: newPassword } : {}),
      client_info: clientInfo(),
    }),
  mfa: () => request<MfaStatus>("GET", "/auth/mfa"),
  mfaSetup: (password: string) => request<{ secret: string; otpauth_uri: string }>("POST", "/auth/mfa/setup", { password }),
  mfaEnable: (code: string) => request<{ backup_codes: string[] }>("POST", "/auth/mfa/enable", { code }),
  mfaDisable: (password: string, code: string) => request<void>("POST", "/auth/mfa/disable", { password, code }),
  mfaBackupCodes: (password: string, code: string) => request<{ backup_codes: string[] }>("POST", "/auth/mfa/backup-codes", { password, code }),
  audit: (query: AuditQuery) => {
    const params = new URLSearchParams()
    for (const [key, value] of Object.entries(query)) {
      if (value !== undefined && value !== "") params.set(key, String(value))
    }
    return request<{ events: AuditEvent[]; total: number }>("GET", `/audit?${params}`)
  },
  logout: () => request<void>("POST", "/auth/logout"),
  changePassword: (current_password: string, new_password: string) =>
    request<void>("POST", "/auth/password", { current_password, new_password }),
  apiKeys: () => request<{ keys: ApiKeyInfo[] }>("GET", "/auth/keys").then((r) => r.keys),
  createApiKey: (name: string, expires_in_days?: number) =>
    request<{ key: string; info: ApiKeyInfo }>("POST", "/auth/keys", { name, expires_in_days }),
  revokeApiKey: (id: string) => request<void>("DELETE", `/auth/keys/${enc(id)}`),
  status: () => request<Status>("GET", "/status"),
  history: (minutes: number) =>
    request<{ interval_seconds: number; samples: MetricsSample[] }>("GET", `/status/history?minutes=${minutes}`),
  plugins: () => request<{ plugins: PluginStatus[]; registry: string; enabled: boolean }>("GET", "/plugins"),
  logs: (query: LogQuery) => {
    const params = new URLSearchParams()
    for (const [key, value] of Object.entries(query)) {
      if (value !== undefined && value !== "") params.set(key, String(value))
    }
    return request<LogPage>("GET", `/logs?${params}`)
  },
  flush: () => request<{ entries: number; tessellations: number }>("POST", "/flush"),
  /** Continuous shipping for point-in-time restore (GET /backups/continuous). */
  continuousBackups: () => request<ContinuousBackups>("GET", "/backups/continuous"),
  /** This hex's restore drill, and starting one now. */
  backupDrill: () => request<BackupDrill>("GET", "/backups/drill"),
  runBackupDrill: () => request<{ started: boolean }>("POST", "/backups/drill"),
  /** The audit archive's configuration and shipping (administrators). */
  auditArchive: () => request<AuditArchive>("GET", "/audit/archive"),
  /** Send the daily digest now (administrators). */
  sendDigest: () => request<{ sent: boolean; text: string }>("POST", "/audit/digest", {}),
  /** The access log, newest first (administrators). */
  accessLog: (q: { login?: string; outcome?: string; since?: number; limit?: number }) => {
    const params = new URLSearchParams()
    for (const [k, v] of Object.entries(q)) if (v !== undefined && v !== "") params.set(k, String(v))
    return request<{ entries: AccessEntry[]; total: number; retention_days: number }>("GET", `/audit/access?${params}`)
  },
  /** Check the archive bucket's Object Lock and write a test object (administrators). */
  checkAuditArchive: () => request<{ ok: boolean; object_lock: string }>("POST", "/audit/archive/check", {}),
  backup: (name?: string) => request<{ name: string; path: string; sequence: number; files: number; linked: number; bytes: number; millis: number; role: string; slices: number; complete: boolean }>("POST", "/backup", name ? { name } : {}),

  tessellations: () => request<{ tessellations: Tessellation[] }>("GET", "/tessellations").then((r) => r.tessellations),
  tessellation: (name: string) => request<Tessellation>("GET", `/tessellations/${enc(name)}`),
  createTessellation: (name: string, kind: "user" | "files" = "user") => request<Tessellation>("POST", "/tessellations", { name, kind }),
  deleteTessellation: (name: string) => request<void>("DELETE", `/tessellations/${enc(name)}`),
  indexes: (tess: string) => request<{ indexes: IndexInfo[] }>("GET", `/tessellations/${enc(tess)}/indexes`).then((r) => r.indexes),
  createIndex: (tess: string, index: NewIndex) => request<IndexInfo>("POST", `/tessellations/${enc(tess)}/indexes`, index),
  dropIndex: (tess: string, name: string) => request<void>("DELETE", `/tessellations/${enc(tess)}/indexes/${enc(name)}`),

  queryDocuments: (tess: string, query: DocumentQuery) => request<DocumentPage>("POST", `/${enc(tess)}/_query`, query),
  document: (tess: string, id: string) => request<ApiDocument>("GET", `/${enc(tess)}/${enc(id)}`),
  insertDocument: (tess: string, data: unknown, ttl?: number) =>
    request<ApiDocument>("POST", `/${enc(tess)}${ttl ? `?ttl=${ttl}` : ""}`, data),
  replaceDocument: (tess: string, id: string, data: unknown, ttl?: number) =>
    request<ApiDocument>("PUT", `/${enc(tess)}/${enc(id)}${ttl ? `?ttl=${ttl}` : ""}`, data),
  deleteDocument: (tess: string, id: string) => request<void>("DELETE", `/${enc(tess)}/${enc(id)}`),
  /** Delete one document; resolves to its delete batch (for undo). */
  deleteDocumentBatch: async (tess: string, id: string): Promise<string | null> => {
    const response = await fetch(`/${enc(tess)}/${enc(id)}`, { method: "DELETE", headers: { Accept: "application/json" } })
    if (!response.ok) {
      const body = (await response.json().catch(() => undefined)) as { error?: { code?: string; message?: string } } | undefined
      throw new ApiError(response.status, body?.error?.code ?? "error", body?.error?.message ?? response.statusText)
    }
    return response.headers.get("x-hexdb-delete-batch")
  },
  deleteWhere: (tess: string, body: { filter?: unknown; all?: boolean; dry_run?: boolean; expect?: number }) =>
    request<DeleteSummary>("POST", `/${enc(tess)}/_delete`, body),
  deleteFolder: (tess: string, folder: string, options: { recursive?: boolean; all?: boolean; dry_run?: boolean; expect?: number }) => {
    const path = folder.split("/").filter(Boolean).map(enc).join("/")
    const query = new URLSearchParams()
    for (const [key, value] of Object.entries(options)) if (value !== undefined && value !== false) query.set(key, String(value))
    return request<DeleteSummary>("DELETE", `/${enc(tess)}/_folders${path ? `/${path}` : ""}?${query}`)
  },
  deletes: (params: { by?: string; tessellation?: string; kind?: string; limit?: number; offset?: number } = {}) => {
    const query = new URLSearchParams()
    for (const [key, value] of Object.entries(params)) if (value !== undefined && value !== "") query.set(key, String(value))
    return request<{ batches: DeleteBatch[]; total: number }>("GET", `/deletes?${query}`)
  },
  deleteBatch: (batch: string) => request<DeleteBatch>("GET", `/deletes/${enc(batch)}`),
  restoreBatch: (batch: string, skipExisting = false) => request<RestoreSummary>("POST", `/deletes/${enc(batch)}/restore?skip_existing=${skipExisting}`),
  purgeBatch: (batch: string) => request<{ batch: string; purged: number }>("DELETE", `/deletes/${enc(batch)}`),
  aggregate: (tess: string, aggregation: unknown) =>
    request<{ rows: Record<string, unknown>[]; total_groups: number; matched: number }>("POST", `/${enc(tess)}/_aggregate`, aggregation),

  files: (tess: string, query: DocumentQuery) =>
    request<{ documents: FileDoc[]; total: number | null; next: string | null }>("POST", `/${enc(tess)}/_query`, query),
  file: (tess: string, id: string) => request<FileDoc>("GET", `/${enc(tess)}/${enc(id)}`),
  patchFile: (tess: string, id: string, changes: Partial<Pick<FileDoc, "name" | "path" | "tags" | "description">>) =>
    request<FileDoc>("PATCH", `/${enc(tess)}/${enc(id)}`, changes),
  trashFile: (tess: string, id: string) => request<void>("DELETE", `/${enc(tess)}/${enc(id)}`),
  trash: (tess: string) => request<{ documents: FileDoc[]; total: number }>("GET", `/${enc(tess)}/_trash`),
  restoreFile: (tess: string, id: string, name?: string) =>
    request<FileDoc>("POST", `/${enc(tess)}/_trash/${enc(id)}/restore${name ? `?name=${enc(name)}` : ""}`),
  purgeFile: (tess: string, id: string) => request<void>("DELETE", `/${enc(tess)}/_trash/${enc(id)}`),
  emptyTrash: (tess: string) => request<{ purged: number }>("DELETE", `/${enc(tess)}/_trash`),
  restoreVersion: (tess: string, id: string, version: number) => request<FileDoc>("POST", `/${enc(tess)}/${enc(id)}/versions/${version}/restore`),
  reextract: (tess: string, id?: string) => request<{ queued: number }>("POST", `/${enc(tess)}/_reextract${id ? `?id=${enc(id)}` : ""}`),

  users: () => request<{ users: User[] }>("GET", "/users").then((r) => r.users),
  createUser: (user: NewUser) => request<User>("POST", "/users", user),
  updateUser: (id: string, changes: UserChanges) => request<User>("PATCH", `/users/${enc(id)}`, changes),
  deleteUser: (id: string) => request<void>("DELETE", `/users/${enc(id)}`),

  roles: () => request<{ roles: Role[] }>("GET", "/roles").then((r) => r.roles),
  roleCatalog: () => request<{ roles: Role[]; permissions: PermissionInfo[] }>("GET", "/roles"),

  /** Whether a ClamAV answers at `address` (empty: the one in use), before it's saved. */
  testScanner: (address: string) => request<{ ok: boolean; version?: string; error?: string }>("POST", "/quarantine/test-scanner", { address }),
  settings: () => request<SettingsResponse>("GET", "/settings"),
  saveSettings: (changes: Record<string, number | boolean | null>) => request<SettingsResponse>("PUT", "/settings", changes),
  config: () => request<LatticeConfig>("GET", "/config"),
  saveConfig: (changes: Record<string, unknown>, options: { comment?: string; base_version?: number }) =>
    request<LatticeConfig>("PUT", "/config", { changes, ...options }),
  configHistory: (limit = 50) => request<{ versions: ConfigVersionSummary[]; total: number }>("GET", `/config/history?limit=${limit}`),
  aiStatus: () => request<AiStatus>("GET", "/ai"),
  aiTest: () => request<AiTestResult>("POST", "/ai/test", {}),
  aiEstimate: () => request<AiEstimate>("GET", "/ai/estimate"),
  aiTagFiles: (tess: string) => request<{ queued: number }>("POST", `/${enc(tess)}/_ai_tag`),
  aiPickThumbnails: (tess: string) => request<{ queued: number }>("POST", `/${enc(tess)}/_ai_thumbnails`),
  rollbackConfig: (version: number, comment?: string) => request<LatticeConfig>("POST", "/config/rollback", { version, comment }),
  joinInfo: (password: string) => request<JoinInfo>("POST", "/join", { password }),

  analyzers: () => request<{ analyzers: Analyzer[] }>("GET", "/analyzers").then((r) => r.analyzers),
  analyze: (analyzer: string, text: string) =>
    request<{ index_tokens: string[]; query_tokens: string[]; pipeline: string }>("POST", "/analyzers/_analyze", { analyzer, text }),
  advice: (tess: string, ai = false) => request<Advice>("GET", `/tessellations/${enc(tess)}/advice${ai ? "?ai=true" : ""}`),
  schemas: (tess: string) => request<Schemas>("GET", `/tessellations/${enc(tess)}/schemas`),
  addSchema: (tess: string, schema: unknown) => request<SchemaVersion>("POST", `/tessellations/${enc(tess)}/schemas`, schema),
  inferSchema: (tess: string) => request<InferredSchema>("GET", `/tessellations/${enc(tess)}/schemas/infer`),
  checkSchema: (tess: string, schema: unknown) => request<SchemaCheck>("POST", `/tessellations/${enc(tess)}/schemas/check`, schema),
  dropSchemas: (tess: string) => request<void>("DELETE", `/tessellations/${enc(tess)}/schemas`),
  /** The values behind vault tokens (null for tokens that aren't vault tokens of this tessellation). Audited. */
  detokenize: (tess: string, tokens: string[]) =>
    request<{ values: Record<string, string | null> }>("POST", `/tessellations/${enc(tess)}/detokenize`, { tokens }).then((r) => r.values),
  savePendingSchema: (tess: string, schema: unknown) => request<Schemas>("PUT", `/tessellations/${enc(tess)}/schemas/pending`, schema),
  applyPendingSchema: (tess: string) => request<SchemaVersion>("POST", `/tessellations/${enc(tess)}/schemas/pending/apply`),
  discardPendingSchema: (tess: string) => request<void>("DELETE", `/tessellations/${enc(tess)}/schemas/pending`),
  updates: () => request<Updates>("GET", "/updates"),
  partitions: () => request<Partitions>("GET", "/status/partitions"),
  formPartition: (hexes: string[], password: string) => request<Partitions>("POST", "/status/partitions/form", { hexes, password }),
  moveSlice: (slice: number, to: number, password: string) => request<SliceMove>("POST", "/status/partitions/move", { slice, to, password }),
  abortSliceMove: (password: string) => request<SliceMove>("POST", "/status/partitions/move/abort", { password }),
  undoSliceMove: (id: string, password: string) => request<SliceMove>("POST", "/status/partitions/move/undo", { id, password }),
  setRebalancing: (paused: boolean, password: string) => request<unknown>("POST", "/status/partitions/rebalance", { paused, password }),
  removePartition: (partition: number, password: string) => request<unknown>("POST", "/status/partitions/remove", { partition, password }),
  startRollout: () => request<Rollout>("POST", "/updates/rollout"),
  rollbackSchema: (tess: string, to: number, migration: unknown[] = []) =>
    request<SchemaVersion>("POST", `/tessellations/${enc(tess)}/schemas/rollback`, { to, migration }),

  triggers: () => request<{ triggers: Trigger[] }>("GET", "/triggers").then((r) => r.triggers),
  createTrigger: (trigger: Trigger) => request<Trigger>("POST", "/triggers", trigger),
  updateTrigger: (name: string, trigger: Trigger) => request<Trigger>("PUT", `/triggers/${enc(name)}`, trigger),
  deleteTrigger: (name: string) => request<void>("DELETE", `/triggers/${enc(name)}`),

  queues: () => request<{ queues: QueueConfig[] }>("GET", "/queues").then((r) => r.queues),
  queue: (name: string) => request<QueueStats>("GET", `/queues/${enc(name)}`),
  createQueue: (config: Omit<QueueConfig, "created" | "created_by">) => request<QueueConfig>("POST", "/queues", config),
  deleteQueue: (name: string) => request<void>("DELETE", `/queues/${enc(name)}`),
  sendToQueue: (name: string, messages: { body: unknown; delay_seconds?: number }[]) => request<{ ids: (string | null)[] }>("POST", `/queues/${enc(name)}/messages`, { messages }),
  receiveFromQueue: (name: string, max: number) => request<{ messages: QueueMessage[] }>("POST", `/queues/${enc(name)}/receive`, { max }).then((r) => r.messages),
  ackQueue: (name: string, receipts: string[]) => request<{ acked: number; stale: number }>("POST", `/queues/${enc(name)}/ack`, { receipts }),
  releaseQueue: (name: string, receipts: string[]) => request<{ released: number; stale: number }>("POST", `/queues/${enc(name)}/nack`, { receipts }),
  streams: () => request<{ streams: StreamConfig[] }>("GET", "/streams").then((r) => r.streams),
  stream: (name: string) => request<StreamDetail>("GET", `/streams/${enc(name)}`),
  createStream: (config: StreamConfig) => request<StreamConfig>("POST", "/streams", config),
  updateStream: (name: string, config: StreamConfig) => request<StreamConfig>("PUT", `/streams/${enc(name)}`, config),
  deleteStream: (name: string) => request<void>("DELETE", `/streams/${enc(name)}`),
  publish: (name: string, messages: { payload: unknown; key?: string }[]) => request<{ offsets: string[] }>("POST", `/streams/${enc(name)}/messages`, messages),
  readStream: (name: string, after?: string, limit = 50) =>
    request<{ messages: StreamMessage[]; next: string | null }>("GET", `/streams/${enc(name)}/messages?limit=${limit}${after ? `&after=${enc(after)}` : ""}`),

  functions: () => request<{ functions: FunctionDef[] }>("GET", "/functions").then((r) => r.functions),
  createFunction: (def: FunctionDef) => request<FunctionDef>("POST", "/functions", def),
  updateFunction: (name: string, def: FunctionDef) => request<FunctionDef>("PUT", `/functions/${enc(name)}`, def),
  deleteFunction: (name: string) => request<void>("DELETE", `/functions/${enc(name)}`),
  runFunction: (name: string, params: Record<string, unknown>) => request<{ result: unknown; ms: number }>("POST", `/functions/${enc(name)}/run`, { params }),
  schedules: () => request<{ schedules: Schedule[] }>("GET", "/schedules").then((r) => r.schedules),
  createSchedule: (schedule: Schedule) => request<Schedule>("POST", "/schedules", schedule),
  updateSchedule: (name: string, schedule: Schedule) => request<Schedule>("PUT", `/schedules/${enc(name)}`, schedule),
  deleteSchedule: (name: string) => request<void>("DELETE", `/schedules/${enc(name)}`),
  runSchedule: (name: string) => request<{ result: unknown }>("POST", `/schedules/${enc(name)}/run`),
  sql: (query: SqlRequest) => request<SqlResult>("POST", "/sql", query),
  queryShapes: (limit = 50) => request<{ hex: string; shapes: QueryShape[] }>("GET", `/queries/shapes?limit=${limit}`),
  sqlTables: () => request<{ tables: { name: string }[] }>("GET", "/sql/tables").then((r) => r.tables.map((t) => t.name)),
  sqlColumns: (table: string) => request<{ table: string; columns: SqlColumn[] }>("GET", `/sql/columns?table=${enc(table)}`).then((r) => r.columns),
  createRole: (role: RoleInput) => request<Role>("POST", "/roles", role),
  updateRole: (name: string, role: RoleInput) => request<Role>("PATCH", `/roles/${enc(name)}`, role),
  deleteRole: (name: string) => request<void>("DELETE", `/roles/${enc(name)}`),
}

/** A readable message for any error. */
export function errorMessage(e: unknown): string {
  return e instanceof Error ? e.message : String(e)
}
