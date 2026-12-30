// Every setting an administrator can change, in plain words: its topic, its name, one sentence of
// help, and whether it's one of the few most people need or belongs under Advanced. The server
// describes settings too (GET /config and GET /settings); tests/settings-catalog.test.mjs checks
// that none it knows is missing here. No imports, so the test can load this file as it is.

export type Values = (key: string) => unknown

export interface SettingInfo {
  topic: string
  title: string
  help: string
  /** Under "Advanced", closed until it's opened. */
  advanced?: boolean
  /** A heading within the topic. */
  group?: string
  /** Shown only when it matters (a feature is on, a provider is chosen). */
  when?: (value: Values) => boolean
  /** Shown by a card of its own, not in the list. */
  card?: string
  /** What the choices are called. */
  choices?: Record<string, string>
  /** After a number. */
  unit?: string
  placeholder?: string
  /** Something to know before turning it on. */
  warning?: string
  /** Other words people might search for. */
  words?: string
}

export interface Topic {
  id: string
  title: string
  blurb: string
  words: string
}

export const TOPICS: Topic[] = [
  { id: "email", title: "Email", blurb: "Let HexDB send email: alerts, reports and approval requests.", words: "smtp mail sender resend ses postmark" },
  { id: "files", title: "Files and malware scanning", blurb: "Virus scanning, upload limits and approvals.", words: "clamav clamd virus malware antivirus yara scan scanner upload quota approve reviewers quarantine" },
  { id: "ai", title: "AI and Tess", blurb: "Choose an AI provider and what it may do.", words: "openai anthropic claude ollama azure github models chat tagging embeddings tokens budget key" },
  { id: "backups", title: "Backups", blurb: "Keep a copy off your servers and check that it restores.", words: "backup restore s3 bucket point in time recovery drill r2 cloudflare" },
  { id: "alerts", title: "Alerts and reports", blurb: "Who is told when something needs attention, and how.", words: "pagerduty sms twilio slack teams discord webhook digest daily notification security review" },
  { id: "signin", title: "Signing in", blurb: "Session length, lockouts and signing in with your company's provider.", words: "oauth oidc sso single sign-on entra okta auth0 keycloak google login password session lockout" },
  { id: "sharing", title: "Shared links", blurb: "Links that let people without an account open files.", words: "share link public expiry password" },
  { id: "audit", title: "Audit history", blurb: "How long the record of who did what is kept, and a copy no one can change.", words: "audit trail archive retention object lock compliance write once" },
  { id: "apps", title: "Apps and connections", blurb: "Which websites, AI agents and services may connect.", words: "cors origins cross-origin a2a agents mcp integrations plugins webhooks private network" },
  { id: "updates", title: "Updates", blurb: "How your servers move to a new version.", words: "upgrade release fly image version" },
  { id: "performance", title: "Memory, disk and limits", blurb: "How much each server may use, and the largest requests it accepts.", words: "ram memory disk space size limit timeout connections compaction compression wal" },
  { id: "replication", title: "Copies and failover", blurb: "How your servers keep copies of each other's data.", words: "replication replicas quorum acks slicing overseer failover" },
  { id: "history", title: "Change history", blurb: "Every change to these settings, with undo.", words: "history versions rollback roll back undo effective configuration hexdb.toml" },
]

const on = (key: string) => (v: Values) => v(key) === true
const hasProvider = (v: Values) => !["none", undefined, ""].includes(v("ai.provider") as string)
const needsUrl = (p: unknown) => p === "azure_openai" || p === "openai_compatible"
const ownEmbeddings = (v: Values) => !["same", "none", undefined].includes(v("ai.embeddings.provider") as string)

const AI_PROVIDERS = {
  none: "None (AI features off)",
  anthropic: "Anthropic (Claude)",
  openai: "OpenAI",
  github: "GitHub Models",
  azure_openai: "Azure OpenAI",
  openai_compatible: "Another (Ollama, LM Studio, vLLM...)",
}

export const SETTINGS: Record<string, SettingInfo> = {
  // Email
  "email.smtp_url": { topic: "email", title: "Mail server", help: "The address your email provider gives you, with the user name and password in it.", placeholder: "smtps://user:password@smtp.example.com:465" },
  "email.from": { topic: "email", title: "Send from", help: "The name and address people see.", placeholder: "HexDB <hexdb@example.com>" },
  "email.link_url": { topic: "email", title: "Address of this lattice", help: "Where the links in emails go. Without it, emails have no links.", placeholder: "https://hexdb.example.com", words: "public url link" },

  // Files and malware scanning
  "files.scanning": { topic: "files", card: "scanner", title: "Scan uploads for malware", help: "Check every file before it's stored." },
  "files.clamav_address": { topic: "files", card: "scanner", title: "ClamAV address", help: "The ClamAV virus scanner your servers use.", words: "clamd scanner host port 3310" },
  "quotas.default_mb": { topic: "files", group: "Upload limits", title: "Space per person", help: "How much each person may upload. 0 means no limit. You can change it for one person on the Users page.", unit: "MB" },
  "quotas.default_files": { topic: "files", group: "Upload limits", title: "Files per person", help: "How many files each person may upload. 0 means no limit.", unit: "files" },

  // AI and Tess
  "ai.provider": { topic: "ai", title: "AI provider", help: "Whose AI to use, with your own account. Nothing is sent anywhere until you choose one.", choices: AI_PROVIDERS },
  "ai.api_key": { topic: "ai", title: "API key", help: "From your provider's website. It's encrypted, and never shown again.", when: hasProvider },
  "ai.base_url": { topic: "ai", title: "Address of the AI service", help: "Needed for Azure OpenAI and for a server of your own, such as Ollama.", when: (v) => needsUrl(v("ai.provider")), placeholder: "https://…" },
  "ai.model": { topic: "ai", title: "Model", help: "Leave empty for the provider's usual model.", when: hasProvider },
  "ai.monthly_token_budget": { topic: "ai", title: "Monthly limit", help: "AI features pause when they have used this many tokens in a month. 0 means no limit.", when: hasProvider, unit: "tokens", words: "budget cost spend" },
  "ai.chat.enabled": { topic: "ai", group: "Tess, the chat", title: "Let people ask Tess", help: "People with the chat permission can ask about the data they're allowed to read.", when: hasProvider },
  "ai.chat.user_daily_tokens": { topic: "ai", group: "Tess, the chat", title: "Daily limit per person", help: "0 means no limit beyond the monthly one.", when: on("ai.chat.enabled"), unit: "tokens" },
  "ai.tagging.enabled": { topic: "ai", group: "Describe files", title: "Tag new files", help: "The AI adds tags and a description to each file as it's uploaded.", when: hasProvider },
  "ai.tagging.send": { topic: "ai", group: "Describe files", title: "What to send to the AI", help: "The more it sees, the better the tags, and the more tokens each file uses.", when: on("ai.tagging.enabled") },
  "ai.video_thumbnails.enabled": { topic: "ai", group: "Describe files", title: "Pick video thumbnails", help: "The AI chooses the frame that shows a video best.", when: hasProvider },
  "ai.chat.model": { topic: "ai", advanced: true, group: "Tess, the chat", title: "Model for Tess", help: "Leave empty to use the model above. A smaller, cheaper one is usually enough.", when: on("ai.chat.enabled") },
  "ai.chat.max_tokens_per_answer": { topic: "ai", advanced: true, group: "Tess, the chat", title: "Longest answer", help: "The most tokens one answer may use.", when: on("ai.chat.enabled"), unit: "tokens" },
  "ai.chat.max_tokens_per_question": { topic: "ai", advanced: true, group: "Tess, the chat", title: "Limit per question", help: "Everything one question may use, including looking things up.", when: on("ai.chat.enabled"), unit: "tokens" },
  "ai.chat.max_tool_calls": { topic: "ai", advanced: true, group: "Tess, the chat", title: "Lookups per question", help: "How many times Tess may look something up to answer one question.", when: on("ai.chat.enabled") },
  "ai.chat.max_question_chars": { topic: "ai", advanced: true, group: "Tess, the chat", title: "Longest question", help: "", when: on("ai.chat.enabled"), unit: "characters" },
  "ai.chat.max_history": { topic: "ai", advanced: true, group: "Tess, the chat", title: "Earlier messages to remember", help: "How many earlier questions and answers go along with a new one.", when: on("ai.chat.enabled") },
  "ai.chat.client_daily_tokens": { topic: "ai", advanced: true, group: "Tess, the chat", title: "Daily limit per address", help: "For logins many people share, such as a public demo. 0 means no limit.", when: on("ai.chat.enabled"), unit: "tokens" },
  "ai.chat.client_questions_per_minute": { topic: "ai", advanced: true, group: "Tess, the chat", title: "Questions a minute per address", help: "0 means no limit.", when: on("ai.chat.enabled") },
  "ai.tagging.tessellations": { topic: "ai", advanced: true, group: "Describe files", title: "Only tag files in", help: "Names of files tessellations, separated by commas. Empty means all of them.", when: on("ai.tagging.enabled") },
  "ai.tagging.video_frames": { topic: "ai", advanced: true, group: "Describe files", title: "Frames sent per video", help: "Used when video frames are sent to the AI.", when: on("ai.tagging.enabled"), unit: "frames" },
  "ai.max_tokens_per_file": { topic: "ai", advanced: true, group: "Describe files", title: "Limit per file", help: "The most tokens one file may use.", when: hasProvider, unit: "tokens" },
  "ai.video_thumbnails.frames": { topic: "ai", advanced: true, group: "Describe files", title: "Frames to choose from", help: "How many frames the AI sees when it picks a video's thumbnail.", when: on("ai.video_thumbnails.enabled"), unit: "frames" },
  "ai.embeddings.provider": {
    topic: "ai", advanced: true, group: "Search by meaning", title: "Provider for search by meaning",
    help: "Turns text into numbers so searches find similar documents. Anthropic doesn't offer this, so choose another one with it.",
    choices: { same: "Same as above", none: "None", openai: "OpenAI", voyage: "Voyage AI", azure_openai: "Azure OpenAI", github: "GitHub Models", openai_compatible: "Another (Ollama...)" },
    words: "embeddings vector similarity",
  },
  "ai.embeddings.model": { topic: "ai", advanced: true, group: "Search by meaning", title: "Model for search by meaning", help: "Leave empty for the usual one. Changing it processes every document again, which uses tokens.", when: (v) => ownEmbeddings(v) || hasProvider(v), words: "embeddings vector" },
  "ai.embeddings.base_url": { topic: "ai", advanced: true, group: "Search by meaning", title: "Address of that service", help: "Needed for Azure OpenAI and for a server of your own.", when: (v) => needsUrl(v("ai.embeddings.provider")), words: "embeddings" },
  "ai.embeddings.api_key": { topic: "ai", advanced: true, group: "Search by meaning", title: "Key for that service", help: "", when: ownEmbeddings, words: "embeddings" },
  "ai.embeddings.user_daily_tokens": { topic: "ai", advanced: true, group: "Search by meaning", title: "Daily search limit per person", help: "0 means no limit beyond the monthly one.", when: (v) => ownEmbeddings(v) || hasProvider(v), unit: "tokens", words: "embeddings" },
  "ai.max_concurrent_calls": { topic: "ai", advanced: true, group: "Limits", title: "Calls at the same time", help: "How many AI requests one server makes at once. 0 means no limit.", when: hasProvider },

  // Backups
  "backup.continuous.enabled": { topic: "backups", title: "Keep a copy in cloud storage", help: "Copies every change to a bucket as it happens, so you can go back to any moment.", words: "point in time s3 continuous" },
  "backup.continuous.endpoint": { topic: "backups", title: "Storage address", help: "Any S3-compatible storage works: AWS, Cloudflare R2, Backblaze and others.", when: on("backup.continuous.enabled"), placeholder: "https://s3.us-east-1.amazonaws.com" },
  "backup.continuous.bucket": { topic: "backups", title: "Bucket", help: "The bucket to copy to.", when: on("backup.continuous.enabled") },
  "backup.continuous.region": { topic: "backups", title: "Region", help: "Leave empty for us-east-1.", when: on("backup.continuous.enabled"), placeholder: "us-east-1" },
  "backup.continuous.access_key_id": { topic: "backups", title: "Access key ID", help: "On AWS, leave the ID and secret empty to use the server's own role.", when: on("backup.continuous.enabled") },
  "backup.continuous.secret_access_key": { topic: "backups", title: "Secret access key", help: "It's encrypted, and never shown again.", when: on("backup.continuous.enabled") },
  "backup.continuous.retention_days": { topic: "backups", title: "Go back up to", help: "How far back you can restore.", when: on("backup.continuous.enabled"), unit: "days" },
  "backup.drill.every_days": { topic: "backups", title: "Test backups every", help: "Each server restores its newest backup to a scratch copy and checks nothing is missing. 0 turns this off.", unit: "days", words: "drill verify check" },
  "backup.continuous.prefix": { topic: "backups", advanced: true, title: "Folder in the bucket", help: "Leave empty to use the lattice's name.", when: on("backup.continuous.enabled") },
  "backup.continuous.base_hours": { topic: "backups", advanced: true, title: "Full copy every", help: "", when: on("backup.continuous.enabled"), unit: "hours" },
  "backup.continuous.max_lag_seconds": { topic: "backups", advanced: true, title: "Longest wait before copying", help: "The most recent changes you could lose if every server were gone.", when: on("backup.continuous.enabled"), unit: "seconds" },
  "backup.drill.history": {
    topic: "backups", advanced: true, title: "Test the cloud copy too", help: "One server downloads the copy from the bucket, restores it and checks it.", when: on("backup.continuous.enabled"),
    warning: "This downloads your whole history each time, and storage providers charge for downloads. With a lot of data, that can cost more than storing it.",
  },

  // Alerts and reports
  "alerts.pagerduty.routing_key": { topic: "alerts", card: "channels", title: "PagerDuty key", help: "" },
  "alerts.twilio.account_sid": { topic: "alerts", card: "channels", title: "Text messages (Twilio)", help: "" },
  "alerts.twilio.auth_token": { topic: "alerts", card: "channels", title: "Twilio token", help: "" },
  "alerts.twilio.from": { topic: "alerts", card: "channels", title: "Text messages from", help: "" },
  "alerts.twilio.to": { topic: "alerts", card: "channels", title: "Text messages to", help: "" },
  "alerts.chat.webhook_urls": { topic: "alerts", card: "channels", title: "Slack, Teams or Discord", help: "" },
  "alerts.webhook.url": { topic: "alerts", card: "channels", title: "Webhook address", help: "" },
  "alerts.webhook.signing_secret": { topic: "alerts", card: "channels", title: "Webhook signing secret", help: "" },
  "security.review.notify_severity": { topic: "alerts", card: "channels", title: "How serious before you're told", help: "" },
  "security.review.enabled": { topic: "alerts", group: "AI security reviews", title: "Have an AI look for attacks", help: "It reads a summary of the audit trail on a schedule and tells you about anything suspicious. Needs an AI provider." },
  "security.review.interval_hours": { topic: "alerts", group: "AI security reviews", title: "Look every", help: "", when: on("security.review.enabled"), unit: "hours" },
  "security.review.recipients": { topic: "alerts", group: "AI security reviews", title: "Email findings to", help: "Addresses separated by commas. Empty means every administrator with an email address.", when: on("security.review.enabled") },
  "security.digest.enabled": { topic: "alerts", card: "digest", title: "Daily email report", help: "" },
  "security.digest.hour": { topic: "alerts", card: "digest", title: "Time of the daily report", help: "" },
  "security.digest.recipients": { topic: "alerts", card: "digest", title: "Who gets the daily report", help: "" },
  "security.digest.tables": { topic: "alerts", card: "digest", title: "Extra tables in the daily report", help: "" },

  // Signing in
  "security.session_hours": { topic: "signin", title: "Stay signed in for", help: "Then people sign in again.", unit: "hours" },
  "security.max_failed_logins": { topic: "signin", title: "Wrong passwords allowed", help: "After this many, signing in is paused.", unit: "tries" },
  "security.lockout_minutes": { topic: "signin", title: "Pause for", help: "How long signing in stays paused after too many wrong passwords.", unit: "minutes" },
  "oauth.issuer": { topic: "signin", group: "Your company's sign-in provider", title: "Provider address", help: "For programs that call HexDB with tokens from Entra ID, Okta, Auth0, Keycloak or Google. Leave empty to turn this off.", placeholder: "https://login.example.com/", words: "issuer sso" },
  "oauth.audience": { topic: "signin", group: "Your company's sign-in provider", title: "Audience", help: "The API identifier you registered for HexDB at the provider.", when: (v) => !!v("oauth.issuer") },
  "oauth.resource": { topic: "signin", group: "Your company's sign-in provider", title: "Public address of this lattice", help: "Tokens issued for this address are accepted too. AI apps that connect over MCP need it.", when: (v) => !!v("oauth.issuer"), placeholder: "https://hexdb.example.com" },
  "oauth.user_claim": { topic: "signin", group: "Your company's sign-in provider", title: "How to recognize a person", help: "The part of the token that holds their HexDB login or email address.", when: (v) => !!v("oauth.issuer"), words: "claim" },

  // Shared links
  "sharing.enabled": { topic: "sharing", title: "Allow shared links", help: "People with the share permission can make links to files and folders." },
  "sharing.require_password": { topic: "sharing", title: "Always ask for a password", help: "Every new link gets one.", when: (v) => v("sharing.enabled") !== false },
  "sharing.default_days": { topic: "sharing", title: "Links last", help: "Unless the person making one chooses otherwise. 0 means they don't expire.", when: (v) => v("sharing.enabled") !== false, unit: "days" },
  "sharing.max_days": { topic: "sharing", title: "Longest a link may last", help: "0 means links may last forever.", when: (v) => v("sharing.enabled") !== false, unit: "days" },

  // Audit history
  "security.audit_retention_days": { topic: "audit", title: "Keep the audit trail for", help: "At least 30 days. 0 keeps it forever.", unit: "days" },
  "security.access_log_days": { topic: "audit", title: "Keep sign-in locations for", help: "What the Sign-ins page shows.", unit: "days" },
  "security.audit_archive.provider": { topic: "audit", card: "archive", title: "Write-once copy of the audit trail", help: "" },
  "security.audit_archive.endpoint": { topic: "audit", card: "archive", title: "Archive storage address", help: "" },
  "security.audit_archive.bucket": { topic: "audit", card: "archive", title: "Archive bucket", help: "" },
  "security.audit_archive.prefix": { topic: "audit", card: "archive", title: "Archive folder", help: "" },
  "security.audit_archive.region": { topic: "audit", card: "archive", title: "Archive region", help: "" },
  "security.audit_archive.access_key_id": { topic: "audit", card: "archive", title: "Archive access key ID", help: "" },
  "security.audit_archive.secret_access_key": { topic: "audit", card: "archive", title: "Archive secret key", help: "" },

  // Apps and connections
  "integrations.mcp.enabled": { topic: "apps", title: "Let Tess read other services", help: "Such as Jira, GitHub or Confluence, through connections you set up on the Integrations page.", words: "mcp external" },
  "a2a.enabled": { topic: "apps", title: "Let other AI agents ask questions", help: "They ask Tess, as the user whose key they hold, so Tess has to be on.", words: "a2a agent2agent" },
  "cors.allowed_origins": { topic: "apps", title: "Websites that may use the API", help: "Web apps that call HexDB from the browser. Separate addresses with commas, or use * for any.", placeholder: "https://app.example.com", words: "cors cross-origin" },
  "plugins.enabled": { topic: "apps", title: "Load plugins", help: "Start this server's plugins when it starts." },
  "streams.private_networks": { topic: "apps", advanced: true, title: "Streams may call private addresses", help: "Lets streams send to servers on your own network. Off is safer.", words: "webhook internal" },
  "a2a.push_private_networks": { topic: "apps", advanced: true, title: "Agent notifications may call private addresses", help: "For AI agents on your own network. Off is safer.", when: on("a2a.enabled"), words: "a2a webhook" },

  // Updates
  "updates.fly_token": { topic: "updates", title: "Fly.io deploy token", help: "Only for servers on Fly.io: lets HexDB move them to a new version for you.", words: "fly machines" },
  "updates.image": { topic: "updates", title: "Image to use", help: "Only for servers on Fly.io. Leave empty for the official HexDB image.", placeholder: "ghcr.io/dreaminhex/hexdb" },

  // Memory, disk and limits (this server)
  "memory.ram_mb": { topic: "performance", title: "Memory for documents", help: "More means fewer trips to disk.", unit: "MB" },
  "storage.disk_mb": { topic: "performance", title: "Disk space", help: "When it's full, adding data stops, but deleting still works.", unit: "MB" },
  "limits.max_document_kb": { topic: "performance", title: "Largest document", help: "", unit: "KB" },
  "limits.max_request_mb": { topic: "performance", title: "Largest request", help: "For bulk writes and queries.", unit: "MB" },
  "limits.request_timeout_seconds": { topic: "performance", advanced: true, group: "Requests", title: "Longest a request may take", help: "", unit: "seconds" },
  "limits.header_timeout_seconds": { topic: "performance", advanced: true, group: "Requests", title: "Close idle connections after", help: "Also how long a program has to start its request.", unit: "seconds" },
  "limits.max_connections": { topic: "performance", advanced: true, group: "Requests", title: "Connections at once", help: "" },
  "limits.max_connections_per_client": { topic: "performance", advanced: true, group: "Requests", title: "Connections per address", help: "" },
  "limits.sql_max_rows": { topic: "performance", advanced: true, group: "Requests", title: "Documents one SQL read may return", help: "For SQL with joins, subqueries or expressions." },
  "limits.sql_max_mb": { topic: "performance", advanced: true, group: "Requests", title: "Memory one SQL query may use", help: "", unit: "MB" },
  "storage.wal_sync": { topic: "performance", advanced: true, group: "Disk", title: "Wait for the disk on every write", help: "On is safest. Off is faster, but a power cut can lose the latest writes.", words: "fsync wal durability" },
  "storage.change_history_hours": { topic: "performance", advanced: true, group: "Disk", title: "Keep recent changes for", help: "Lets copies and plugins catch up after being offline. 0 keeps none.", unit: "hours" },
  "storage.change_history_mb": { topic: "performance", advanced: true, group: "Disk", title: "Space for recent changes", help: "", unit: "MB" },
  "storage.compaction_frequency": { topic: "performance", advanced: true, group: "Disk", title: "Tidy files on disk every", help: "", unit: "seconds", words: "compaction sstable" },
  "storage.wal_flush_check_frequency": { topic: "performance", advanced: true, group: "Disk", title: "Check for documents to save every", help: "", unit: "seconds", words: "flush wal" },
  "compression.compression_level": { topic: "performance", advanced: true, group: "Disk", title: "Compression level", help: "Higher saves space and takes longer. 0 is the usual level.", words: "zstandard zstd" },
  "memory.ttl_scan_frequency": { topic: "performance", advanced: true, group: "Disk", title: "Remove expired documents every", help: "", unit: "seconds", words: "ttl" },

  // Copies and failover (this server)
  "replication.min_acks": { topic: "replication", title: "Copies before a write counts as saved", help: "How many other servers must have a write before HexDB says it's saved. 0 is fastest, but a failover can lose the latest writes.", words: "synchronous durability" },
  "replication.quorum": { topic: "replication", title: "Servers that must be connected", help: "The lead server stops accepting writes when it sees fewer than this. 0 turns the check off.", words: "quorum split brain" },
  "replication.forward_writes": { topic: "replication", title: "Pass writes to the lead server", help: "Programs can then write to any server. Off, only the lead server (the Overseer) accepts writes." },
  "replication.ack_timeout_ms": { topic: "replication", advanced: true, title: "How long to wait for copies", help: "After this, the write is answered with an error.", unit: "ms" },
  "replication.slicing": { topic: "replication", advanced: true, title: "Split copies between servers", help: "With three or more servers, each copy keeps only part of the data.", words: "slices" },
  "replication.slice_copies": { topic: "replication", advanced: true, title: "Servers that keep each part", help: "Used when copies are split.", words: "slices" },
  "replication.recent_changes": { topic: "replication", advanced: true, title: "Recent changes a copy keeps", help: "Helps a server take over quickly when copies are split.", words: "slices" },
}
