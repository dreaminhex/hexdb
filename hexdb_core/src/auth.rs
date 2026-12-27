// HexDB Core Authentication and Authorization
//
// Every API request except a short public list (health, sign-in, the admin
// UI's static files, and hex-to-hex endpoints with their own credentials) must
// carry one of:
//
//   * a session token, from `POST /auth/login`, sent as the `hexdb_session`
//     cookie (the admin UI; HttpOnly, so scripts can't read it) or as
//     `Authorization: Bearer hxs.…`;
//   * an API key, `Authorization: Bearer hxk_…`, for scripts and services.
//
// Session tokens are signed (keyed BLAKE3) with a key derived from the lattice
// key, so any hex in the lattice can verify them without a database write.
// They expire after `security.session_hours`. They are revoked by signing out
// (the session ID goes into the `_revoked_sessions` system tessellation until
// it would have expired), and all of a user's sessions are revoked when the
// password changes or the user is locked or deleted (the user's
// `sessions_valid_after` moves forward). The user record is read on every
// request, so role changes and locks take effect immediately.
//
// API keys are random 256-bit secrets. Only a keyed hash is stored (in the
// `_api_keys` system tessellation), and the plaintext is shown once, at
// creation. A key acts with its user's current roles.
//
// Sign-in failures are throttled per login and per client address: after
// `security.max_failed_logins` failures within `lockout_minutes`, further
// attempts are refused until the window passes. Each hex counts in memory,
// and failures are also shared across the lattice: the Overseer records them
// in the `_login_failures` system tessellation (replicas forward theirs), which
// replicates to every hex, so spreading attempts over hexes gains nothing. Unknown logins take as long
// as known ones (a dummy Argon2 verification), and every failure returns the
// same message, so logins can't be enumerated.
//
// Permissions: a role is a named set of permissions, and a user is granted
// roles, each on a list of tessellations (or "*" for all). Tessellation
// permissions apply to the granted tessellations; the others apply everywhere:
//   read         read documents (queries, counts, aggregations, the change feed)
//   write        insert, replace, patch, delete documents (and create the
//                tessellation by inserting into it)
//   manage       delete the tessellation and manage its indexes and schemas
//   upload       add files and new versions of files (files tessellations;
//                also needed to create a files tessellation)
//   delete       move files to the trash and delete them from it (files
//                tessellations; deleting documents needs write)
//   restore      restore files from the trash and earlier versions of files
//   ai           run prompts through the lattice's AI provider (`POST
//                /ai/complete`), which spends its token budget
// A role's restrictions (see `crate::access`) narrow each of these, e.g. to
// files whose `path` starts with a folder.
//   status       server status, metrics history, lattice and storage details
//   logs         the server log
//   audit        the audit trail
//   plugins      the plugin list and delivery state
//   maintenance  flush and compact storage
//   admin        everything, including users, roles, settings and shutdown
// The built-in roles are reader (read), writer (read, write, upload, delete,
// restore), owner (writer's and manage), operator (status, logs, plugins, maintenance), auditor
// (status, audit) and admin (admin). Unknown role names grant nothing.

use crate::{
    audit::AuditEvent,
    crypt::{random_bytes, verify_hash},
    engine::{EngineError, HexDBEngine},
    users::{self, RoleGrant},
};
use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use ulid::Ulid;

/// Cookie holding the session token for the admin UI.
pub const SESSION_COOKIE: &str = "hexdb_session";
/// System tessellation of revoked session IDs.
pub const REVOKED_SESSIONS_TESSELLATION: &str = "_revoked_sessions";
/// System tessellation of API keys (hashes only).
pub const API_KEYS_TESSELLATION: &str = "_api_keys";
/// System tessellation of recent sign-in failures, shared across the lattice.
pub const THROTTLE_TESSELLATION: &str = "_login_failures";

const SESSION_PREFIX: &str = "hxs.";
const API_KEY_PREFIX: &str = "hxk_";

/// A valid Argon2 hash of a random password, verified when a login doesn't
/// exist so that unknown logins take as long as wrong passwords.
static DUMMY_HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn unauthorized(message: impl Into<String>) -> anyhow::Error {
    EngineError::Unauthorized(message.into()).into()
}

fn forbidden(message: impl Into<String>) -> anyhow::Error {
    EngineError::Forbidden(message.into()).into()
}

/// What a request may do to a tessellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Read,
    Write,
    /// Delete the tessellation, manage its indexes.
    Manage,
    /// Add files (files tessellations).
    Upload,
    /// Trash and purge files (files tessellations).
    Delete,
    /// Restore trashed files and earlier versions (files tessellations).
    Restore,
    /// Read the values behind vault tokens.
    Detokenize,
}

impl Permission {
    fn verb(self) -> &'static str {
        match self {
            Permission::Read => "read",
            Permission::Write => "write to",
            Permission::Manage => "manage",
            Permission::Upload => "upload files to",
            Permission::Delete => "delete files in",
            Permission::Restore => "restore files in",
            Permission::Detokenize => "read token values in",
        }
    }

    fn action(self) -> Action {
        match self {
            Permission::Read => Action::Read,
            Permission::Write => Action::Write,
            Permission::Manage => Action::Manage,
            Permission::Upload => Action::Upload,
            Permission::Delete => Action::Delete,
            Permission::Restore => Action::Restore,
            Permission::Detokenize => Action::Detokenize,
        }
    }
}

/// One permission a role can hold (see the module comment).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Read,
    Write,
    Manage,
    Status,
    Logs,
    Audit,
    Plugins,
    Maintenance,
    Admin,
    Upload,
    Delete,
    Restore,
    Ai,
    Chat,
    Share,
    Detokenize,
    Integrations,
}

impl Action {
    pub const ALL: [Action; 17] = [
        Action::Read,
        Action::Write,
        Action::Manage,
        Action::Upload,
        Action::Delete,
        Action::Restore,
        Action::Status,
        Action::Logs,
        Action::Audit,
        Action::Plugins,
        Action::Maintenance,
        Action::Admin,
        Action::Ai,
        Action::Chat,
        Action::Share,
        Action::Detokenize,
        Action::Integrations,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Action::Read => "read",
            Action::Write => "write",
            Action::Manage => "manage",
            Action::Status => "status",
            Action::Logs => "logs",
            Action::Audit => "audit",
            Action::Plugins => "plugins",
            Action::Maintenance => "maintenance",
            Action::Admin => "admin",
            Action::Upload => "upload",
            Action::Delete => "delete",
            Action::Restore => "restore",
            Action::Ai => "ai",
            Action::Chat => "chat",
            Action::Share => "share",
            Action::Detokenize => "detokenize",
            Action::Integrations => "integrations",
        }
    }

    pub fn parse(name: &str) -> Option<Action> {
        Action::ALL.into_iter().find(|a| a.name() == name)
    }

    /// True for permissions that apply to the granted tessellations only.
    pub fn is_scoped(self) -> bool {
        matches!(self, Action::Read | Action::Write | Action::Manage | Action::Upload | Action::Delete | Action::Restore | Action::Detokenize)
    }

    pub fn description(self) -> &'static str {
        match self {
            Action::Read => "Read documents: get, list, query, count, aggregate, and the change feed.",
            Action::Write => "Insert, replace, patch and delete documents.",
            Action::Manage => "Delete tessellations and manage their indexes and schemas.",
            Action::Status => "View server status, metrics, storage and lattice details.",
            Action::Logs => "View the server log.",
            Action::Audit => "View the audit trail.",
            Action::Plugins => "View plugins and their delivery state.",
            Action::Maintenance => "Flush, compact and back up storage.",
            Action::Admin => "Everything, including users, roles, settings and shutdown.",
            Action::Upload => "Upload files and new versions of files, and create files tessellations.",
            Action::Delete => "Move files to the trash and delete them from it.",
            Action::Restore => "Restore files from the trash and earlier versions of files.",
            Action::Ai => "Run prompts through the lattice's AI provider, within its token budget.",
            Action::Chat => "Ask the AI chat about the data you can read, within the chat limits (it never sees more than you can).",
            Action::Share => "Make sharing links to files and folders you can read, for people without an account.",
            Action::Detokenize => "Read the real values behind vault tokens in the granted tessellations (audited).",
            Action::Integrations => "Manage integration connections, rules and import jobs.",
        }
    }
}

/// Role names mapped to their permissions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoleDefinitions(pub HashMap<String, RoleRules>);

/// What a role allows: its permissions, and row filters and field masks per
/// tessellation (see `crate::access`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoleRules {
    pub permissions: Vec<Action>,
    pub restrictions: std::collections::BTreeMap<String, crate::access::Restriction>,
}

impl RoleDefinitions {
    /// The built-in roles alone.
    pub fn builtin() -> Self {
        RoleDefinitions(
            users::BUILTIN_ROLES
                .iter()
                .map(|r| (r.name.to_string(), RoleRules { permissions: r.permissions.to_vec(), restrictions: Default::default() }))
                .collect(),
        )
    }

    /// Resolve a user's grants. Unknown roles grant nothing.
    pub fn resolve(&self, roles: &[RoleGrant]) -> Vec<ResolvedGrant> {
        roles
            .iter()
            .filter_map(|grant| {
                let rules = self.0.get(&grant.name)?;
                Some(ResolvedGrant {
                    role: grant.name.clone(),
                    tessellations: grant.tessellations.clone(),
                    permissions: rules.permissions.clone(),
                    restrictions: rules.restrictions.clone(),
                })
            })
            .collect()
    }
}

/// A grant with its role's permissions looked up.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedGrant {
    pub role: String,
    pub tessellations: Vec<String>,
    pub permissions: Vec<Action>,
    /// Row filters and field masks, by tessellation ("*" for all).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub restrictions: std::collections::BTreeMap<String, crate::access::Restriction>,
}

/// How a request authenticated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Credential {
    Session { session_id: String, expires_at: i64 },
    ApiKey { key_id: String },
    /// An access token from the lattice's OpenID Connect provider (see `crate::oauth`).
    #[serde(rename = "oauth")]
    OAuth { issuer: String, subject: String },
}

/// The authenticated user behind a request.
#[derive(Debug, Clone, Serialize)]
pub struct Principal {
    pub user_id: String,
    pub login: String,
    pub email_address: String,
    pub roles: Vec<RoleGrant>,
    /// The roles' permissions, resolved when the request was authenticated.
    pub grants: Vec<ResolvedGrant>,
    pub credential: Credential,
    /// The user's attributes, for `{"$user": "attributes.<name>"}` in role filters.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub attributes: serde_json::Map<String, serde_json::Value>,
    /// Set for a trigger script's session: the trigger it runs for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
}

impl Principal {
    pub fn new(user_id: String, login: String, email_address: String, roles: Vec<RoleGrant>, credential: Credential, definitions: &RoleDefinitions) -> Self {
        let grants = definitions.resolve(&roles);
        Principal { user_id, login, email_address, roles, grants, credential, attributes: Default::default(), trigger: None }
    }

    /// The same principal, acting for a trigger (from a trigger script's session).
    pub fn with_trigger(mut self, trigger: Option<String>) -> Self {
        self.trigger = trigger;
        self
    }

    /// The same principal with the user's attributes (for role filters).
    pub fn with_attributes(mut self, attributes: serde_json::Map<String, serde_json::Value>) -> Self {
        self.attributes = attributes;
        self
    }

    pub fn is_admin(&self) -> bool {
        self.grants.iter().any(|g| g.permissions.contains(&Action::Admin))
    }

    /// True if the principal holds a permission that isn't tessellation-scoped.
    pub fn has(&self, action: Action) -> bool {
        self.is_admin() || (!action.is_scoped() && self.grants.iter().any(|g| g.permissions.contains(&action)))
    }

    /// Fail with 403 unless the principal holds `action` (see [`Principal::has`]).
    pub fn require_action(&self, action: Action) -> Result<()> {
        if self.has(action) {
            Ok(())
        } else {
            Err(forbidden(format!("This requires the '{}' permission.", action.name())))
        }
    }

    /// Every non-scoped permission held (for the UI).
    pub fn global_permissions(&self) -> Vec<Action> {
        Action::ALL.into_iter().filter(|a| !a.is_scoped() && self.has(*a)).collect()
    }

    /// True if the principal has `permission` on `tessellation`. Managing a
    /// tessellation needs a grant without a row filter or field mask.
    pub fn can(&self, permission: Permission, tessellation: &str) -> bool {
        if self.is_admin() {
            return true;
        }
        let action = permission.action();
        if action == Action::Manage {
            return self.unrestricted(tessellation, action);
        }
        self.grants.iter().any(|grant| {
            grant.permissions.contains(&action) && grant.tessellations.iter().any(|t| t == "*" || t == tessellation)
        })
    }

    /// Fail with 403 unless the principal has `permission` on `tessellation`.
    pub fn require(&self, permission: Permission, tessellation: &str) -> Result<()> {
        if self.can(permission, tessellation) {
            Ok(())
        } else {
            Err(forbidden(format!("You don't have permission to {} '{}'.", permission.verb(), tessellation)))
        }
    }

    /// Fail with 403 unless the principal is an administrator.
    pub fn require_admin(&self) -> Result<()> {
        if self.is_admin() {
            Ok(())
        } else {
            Err(forbidden("This requires the admin role."))
        }
    }
}

// ---------------------------------------------------------------------------
// Session tokens
// ---------------------------------------------------------------------------

/// The signed contents of a session token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionClaims {
    /// User ID.
    pub sub: String,
    /// Session ID (a ULID).
    pub sid: String,
    /// Issued at (epoch milliseconds).
    pub iat: i64,
    /// Expires at (epoch seconds).
    pub exp: i64,
    /// Issued to a trigger's script: its writes don't fire triggers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trg: Option<String>,
}

fn mac(key: &[u8; 32], message: &[u8]) -> blake3::Hash {
    blake3::keyed_hash(key, message)
}

/// Create a signed session token for a user.
pub fn issue_session(key: &[u8; 32], user_id: &str, hours: u64) -> (String, SessionClaims) {
    issue_session_for(key, user_id, hours, None)
}

/// A session token, marked when it's issued to a trigger's script.
pub fn issue_session_for(key: &[u8; 32], user_id: &str, hours: u64, trigger: Option<String>) -> (String, SessionClaims) {
    issue_session_until(key, user_id, jiff::Timestamp::now().as_second() + (hours.clamp(1, 24 * 30) as i64) * 3600, trigger)
}

/// A session token that expires at `expires` (epoch seconds), e.g. one script run's.
pub fn issue_session_until(key: &[u8; 32], user_id: &str, expires: i64, trigger: Option<String>) -> (String, SessionClaims) {
    let now = jiff::Timestamp::now();
    let claims = SessionClaims {
        sub: user_id.to_string(),
        sid: Ulid::generate().to_string(),
        iat: now.as_millisecond(),
        exp: expires.clamp(now.as_second() + 1, now.as_second() + 30 * 24 * 3600),
        trg: trigger,
    };
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap_or_default());
    let signed = format!("{}{}", SESSION_PREFIX, payload);
    let signature = URL_SAFE_NO_PAD.encode(mac(key, signed.as_bytes()).as_bytes());
    (format!("{}.{}", signed, signature), claims)
}

/// Check a session token's signature and expiry. Says nothing about
/// revocation or the user; see [`authenticate`].
pub fn verify_session(key: &[u8; 32], token: &str) -> Option<SessionClaims> {
    if token.len() > 1024 || !token.starts_with(SESSION_PREFIX) {
        return None;
    }
    let (signed, signature) = token.rsplit_once('.')?;
    let signature: [u8; 32] = URL_SAFE_NO_PAD.decode(signature).ok()?.try_into().ok()?;
    // blake3::Hash equality is constant-time.
    if mac(key, signed.as_bytes()) != blake3::Hash::from(signature) {
        return None;
    }
    let payload = URL_SAFE_NO_PAD.decode(signed.strip_prefix(SESSION_PREFIX)?).ok()?;
    let claims: SessionClaims = serde_json::from_slice(&payload).ok()?;
    (claims.exp > jiff::Timestamp::now().as_second()).then_some(claims)
}

// ---------------------------------------------------------------------------
// API keys
// ---------------------------------------------------------------------------

/// An API key as listed (never includes the secret).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiKeyInfo {
    pub id: String,
    pub name: String,
    pub user_id: String,
    pub login: String,
    pub created: i64,
    /// Epoch seconds, or 0 for no expiry.
    pub expires: i64,
    /// Whether the key is hashed with the current lattice secret: false while it's still on a
    /// previous one (it stops working when that one is removed); null if not known yet (a key
    /// from before 2.5.9 that hasn't been used on the Overseer since).
    #[serde(default)]
    pub current_secret: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredApiKey {
    name: String,
    user_id: String,
    login: String,
    /// Hex keyed BLAKE3 hash of the secret.
    secret_hash: String,
    created: i64,
    #[serde(default)]
    expires: i64,
    /// The fingerprint of the lattice secret the hash was made with (see `key_fingerprint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hashed_with: Option<String>,
}

/// Changes to stored API keys (re-hashing, noting their secret, revoking) one at a time, each on
/// the key as it is then: a revoked key is never written back.
static API_KEY_WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Note the lattice secret a key from before 2.5.9 is hashed with, if it's still that key.
async fn note_key_secret(engine: &HexDBEngine, id: Ulid, secret_hash: &str, fingerprint: String) -> Result<()> {
    let _one_at_a_time = API_KEY_WRITES.lock().await;
    let Some(doc) = engine.get_system_document(API_KEYS_TESSELLATION, id).await? else { return Ok(()) };
    let mut stored: StoredApiKey = serde_json::from_value(doc.data_json())?;
    if stored.hashed_with.is_some() || !crate::crypt::constant_time_eq(stored.secret_hash.as_bytes(), secret_hash.as_bytes()) {
        return Ok(());
    }
    stored.hashed_with = Some(fingerprint);
    engine.put_system_document(API_KEYS_TESSELLATION, id, serde_json::to_value(&stored)?, None).await
}

fn api_key_hash_with(lattice_key: &[u8; 32], secret: &str) -> String {
    let key = blake3::derive_key("HexDB 2026 API key hash v1", lattice_key);
    mac(&key, secret.as_bytes()).to_hex().to_string()
}

/// A short public fingerprint of a lattice key, to tell which key a hash was made with.
fn key_fingerprint(lattice_key: &[u8; 32]) -> String {
    hex::encode(&blake3::keyed_hash(lattice_key, b"hexdb-lattice-key-fingerprint").as_bytes()[..8])
}

/// Store an API key's hash under the current lattice key (the Overseer), if
/// it's still `old_hash` and `key` is this hex's current lattice key. Hashes
/// are only ever replaced, never revealed; a stale request changes nothing.
pub async fn store_rehashed_key(engine: &HexDBEngine, id: Ulid, old_hash: &str, new_hash: &str, key: &str) -> Result<bool> {
    if key != key_fingerprint(&engine.config.lattice_key()?) {
        return Ok(false);
    }
    let _one_at_a_time = API_KEY_WRITES.lock().await;
    let Some(doc) = engine.get_system_document(API_KEYS_TESSELLATION, id).await? else { return Ok(false) };
    let Ok(mut stored) = serde_json::from_value::<StoredApiKey>(doc.data_json()) else { return Ok(false) };
    // Already moved (another hex asked first): done.
    if crate::crypt::constant_time_eq(stored.secret_hash.as_bytes(), new_hash.as_bytes()) {
        return Ok(true);
    }
    if !crate::crypt::constant_time_eq(stored.secret_hash.as_bytes(), old_hash.as_bytes()) {
        return Ok(false);
    }
    stored.secret_hash = new_hash.to_string();
    stored.hashed_with = Some(key.to_string());
    engine.put_system_document(API_KEYS_TESSELLATION, id, serde_json::to_value(&stored)?, None).await?;
    tracing::info!("🔑 Re-hashed API key '{}' with the current lattice secret", stored.name);
    Ok(true)
}

fn api_key_hash(engine: &HexDBEngine, secret: &str) -> Result<String> {
    Ok(api_key_hash_with(&engine.config.lattice_key()?, secret))
}

/// Parse `hxk_<ulid>_<secret>`.
fn split_api_key(token: &str) -> Option<(Ulid, &str)> {
    let rest = token.strip_prefix(API_KEY_PREFIX)?;
    let (id, secret) = rest.split_once('_')?;
    if secret.len() < 32 || secret.len() > 128 {
        return None;
    }
    Some((Ulid::from_string(id).ok()?, secret))
}

/// Create an API key for a user. Returns the key (shown once) and its info.
pub async fn create_api_key(engine: &HexDBEngine, owner: &Principal, name: &str, expires_in_days: Option<u64>) -> Result<(String, ApiKeyInfo)> {
    // Names are shown in lists, logs and the daily digest, so they stay on their line.
    let name = crate::access_log::one_line(name);
    let name = name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(EngineError::Invalid("name must be 1-100 characters.".into()).into());
    }
    engine.ensure_writable()?;
    let id = Ulid::generate();
    let secret = URL_SAFE_NO_PAD.encode(random_bytes(32));
    let now = jiff::Timestamp::now().as_second();
    let stored = StoredApiKey {
        name: name.to_string(),
        user_id: owner.user_id.clone(),
        login: owner.login.clone(),
        secret_hash: api_key_hash(engine, &secret)?,
        created: now,
        expires: expires_in_days.map(|d| now + d.clamp(1, 3650) as i64 * 86_400).unwrap_or(0),
        hashed_with: Some(key_fingerprint(&engine.config.lattice_key()?)),
    };
    engine.put_system_document(API_KEYS_TESSELLATION, id, serde_json::to_value(&stored)?, None).await?;
    info!("🔑 API key '{}' created for '{}'.", name, owner.login);
    engine.audit(&owner.login, "auth.key_create", &owner.login, serde_json::json!({ "key_id": id.to_string(), "name": name })).await;
    let info = ApiKeyInfo {
        id: id.to_string(),
        name: stored.name,
        user_id: stored.user_id,
        login: stored.login,
        created: stored.created,
        expires: stored.expires,
        current_secret: Some(true),
    };
    Ok((format!("{}{}_{}", API_KEY_PREFIX, id, secret), info))
}

/// An API key's name, while the key exists.
pub async fn api_key_name(engine: &HexDBEngine, key_id: &str) -> Option<String> {
    let id = Ulid::from_string(key_id).ok()?;
    let doc = engine.get_system_document(API_KEYS_TESSELLATION, id).await.ok()??;
    Some(crate::access_log::one_line(&serde_json::from_value::<StoredApiKey>(doc.data_json()).ok()?.name))
}

/// API keys, all of them or one user's.
pub async fn list_api_keys(engine: &HexDBEngine, user_id: Option<&str>) -> Result<Vec<ApiKeyInfo>> {
    if !engine.tessellation_exists(API_KEYS_TESSELLATION) {
        return Ok(Vec::new());
    }
    let page = engine.list_documents(API_KEYS_TESSELLATION, None, usize::MAX).await?;
    let current = key_fingerprint(&engine.config.lattice_key()?);
    Ok(page
        .documents
        .iter()
        .filter_map(|doc| {
            let k: StoredApiKey = serde_json::from_value(doc.data_json()).ok()?;
            (user_id.is_none_or(|u| u == k.user_id)).then(|| ApiKeyInfo {
                id: doc.id.to_string(),
                // Keys made before names were kept to one line.
                name: crate::access_log::one_line(&k.name),
                user_id: k.user_id,
                login: k.login,
                created: k.created,
                expires: k.expires,
                current_secret: k.hashed_with.as_ref().map(|f| *f == current),
            })
        })
        .collect())
}

/// Delete an API key. Non-admins may only delete their own. Returns false if missing.
pub async fn revoke_api_key(engine: &HexDBEngine, by: &Principal, key_id: &str) -> Result<bool> {
    let Ok(id) = Ulid::from_string(key_id) else { return Ok(false) };
    let _one_at_a_time = API_KEY_WRITES.lock().await;
    let Some(doc) = engine.get_system_document(API_KEYS_TESSELLATION, id).await? else { return Ok(false) };
    let mut stored: StoredApiKey = serde_json::from_value(doc.data_json())?;
    stored.name = crate::access_log::one_line(&stored.name);
    if stored.user_id != by.user_id && !by.is_admin() {
        return Ok(false);
    }
    engine.ensure_writable()?;
    engine.delete_system_document(API_KEYS_TESSELLATION, id).await?;
    info!("🔑 API key '{}' of '{}' revoked by '{}'.", stored.name, stored.login, by.login);
    engine.audit(&by.login, "auth.key_revoke", &stored.login, serde_json::json!({ "key_id": key_id, "name": stored.name })).await;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

/// Resolve a bearer token or session cookie to a principal. `Ok(None)` means
/// the credential is not valid (expired, revoked, unknown, or the user is
/// locked or gone).
pub async fn authenticate(engine: &HexDBEngine, token: &str) -> Result<Option<Principal>> {
    let token = token.trim();
    if token.starts_with(SESSION_PREFIX) {
        // Sessions signed with a previous lattice key stay valid during a rotation.
        let Some(claims) = engine.config.session_keys()?.iter().find_map(|key| verify_session(key, token)) else { return Ok(None) };
        // A script run that ended without its cleanup: refused here before its revocation is written.
        if crate::functions::is_abandoned_session(&claims.sid) {
            return Ok(None);
        }
        if let Ok(sid) = Ulid::from_string(&claims.sid) {
            if engine.get_system_document(REVOKED_SESSIONS_TESSELLATION, sid).await?.is_some() {
                return Ok(None);
            }
        }
        let Some((user_id, user)) = users::find_by_id(engine, &claims.sub).await? else { return Ok(None) };
        if user.is_locked || claims.iat <= user.sessions_valid_after {
            return Ok(None);
        }
        let definitions = users::role_definitions(engine).await?;
        return Ok(Some(Principal::new(
            user_id.to_string(),
            user.login,
            user.email_address,
            user.roles,
            Credential::Session { session_id: claims.sid, expires_at: claims.exp },
            &definitions,
        )
        .with_attributes(user.attributes)
        .with_trigger(claims.trg)));
    }
    if let Some((id, secret)) = split_api_key(token) {
        let Some(doc) = engine.get_system_document(API_KEYS_TESSELLATION, id).await? else { return Ok(None) };
        let Ok(mut stored) = serde_json::from_value::<StoredApiKey>(doc.data_json()) else { return Ok(None) };
        // The hash is keyed by the lattice key; after a rotation, a key hashed
        // with a previous one is re-hashed with the current one.
        let lattice_keys = engine.config.lattice_keys()?;
        let Some(matched) = lattice_keys
            .iter()
            .position(|k| crate::crypt::constant_time_eq(api_key_hash_with(k, secret).as_bytes(), stored.secret_hash.as_bytes()))
        else {
            return Ok(None);
        };
        if matched == 0 && stored.hashed_with.is_none() && engine.is_writable() {
            // A key from before 2.5.9: note the secret it's hashed with (once), for rotation status.
            if let Err(e) = note_key_secret(engine, id, &stored.secret_hash, key_fingerprint(&lattice_keys[0])).await {
                tracing::debug!("Couldn't note an API key's lattice secret: {:#}", e);
            }
        }
        if matched > 0 {
            let new_hash = api_key_hash_with(&lattice_keys[0], secret);
            if engine.is_writable() {
                let old_hash = std::mem::replace(&mut stored.secret_hash, new_hash.clone());
                if let Err(e) = store_rehashed_key(engine, id, &old_hash, &new_hash, &key_fingerprint(&lattice_keys[0])).await {
                    warn!("⚠️ Couldn't re-hash API key '{}' with the current lattice key: {:#}", stored.name, e);
                }
            } else {
                // A replica can't write: it asks the Overseer, which stores the
                // new hash only if it also uses this lattice key (every hex
                // has the new secret), so a key used only for reads on
                // replicas survives the old secret's removal.
                // Asked again after 10 s until the Overseer confirms it stored the new hash (it
                // can't while it still uses the old key), then left alone for 5 minutes. No answer
                // at all (no Overseer known yet, as just after a restart): asked again on the
                // key's next use a second later, so the key isn't left on the old hash.
                static ASKED: std::sync::Mutex<Vec<(Ulid, std::time::Instant, std::time::Duration)>> = std::sync::Mutex::new(Vec::new());
                let due = {
                    let mut asked = ASKED.lock().unwrap();
                    asked.retain(|(_, at, wait)| at.elapsed() < *wait);
                    !asked.iter().any(|(k, _, _)| *k == id)
                };
                if due {
                    let body = serde_json::json!({ "id": id.to_string(), "old_hash": stored.secret_hash, "new_hash": new_hash, "key": key_fingerprint(&lattice_keys[0]) });
                    let ask = crate::replication::post_to_overseer_for(engine, "/lattice/rehash-key", &body, std::time::Duration::from_secs(2));
                    let wait = match ask.await {
                        Ok(answer) if serde_json::from_slice::<serde_json::Value>(&answer).ok().is_some_and(|v| v["stored"] == true) => 300,
                        Ok(_) => 10,
                        Err(e) => {
                            tracing::debug!("Couldn't ask the Overseer to re-hash an API key: {:#}", e);
                            1
                        }
                    };
                    let wait = std::time::Duration::from_secs(wait);
                    ASKED.lock().unwrap().push((id, std::time::Instant::now(), wait));
                }
            }
        }
        if stored.expires > 0 && stored.expires <= jiff::Timestamp::now().as_second() {
            return Ok(None);
        }
        let Some((user_id, user)) = users::find_by_id(engine, &stored.user_id).await? else { return Ok(None) };
        if user.is_locked {
            return Ok(None);
        }
        let definitions = users::role_definitions(engine).await?;
        return Ok(Some(Principal::new(
            user_id.to_string(),
            user.login,
            user.email_address,
            user.roles,
            Credential::ApiKey { key_id: id.to_string() },
            &definitions,
        )
        .with_attributes(user.attributes)));
    }
    if crate::oauth::looks_like_jwt(token) {
        return engine.oauth.authenticate(engine, token).await;
    }
    Ok(None)
}

/// A successful sign-in.
pub struct SignIn {
    pub token: String,
    pub claims: SessionClaims,
    pub principal: Principal,
}

/// The address a throttle counts a client by: IPv4 as is, IPv6 by its /64.
/// A home connection or a server gets a whole /64, so counting single IPv6
/// addresses would let one client rotate through them.
pub fn client_bucket(client: &str) -> String {
    match client.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
        _ => client.to_string(),
    }
}

/// Check a login, password and (with MFA) one-time code, and start a session.
/// A password that must be changed (`password_change_required`) starts a session
/// only together with `new_password`, which then replaces it.
pub async fn login(engine: &HexDBEngine, login: &str, password: &str, code: Option<&str>, new_password: Option<&str>, client: &str) -> Result<SignIn> {
    let throttle = &engine.login_throttle;
    let login_key = format!("login:{}", login.trim().to_ascii_lowercase());
    let client_key = format!("client:{}", client_bucket(client));
    let blocked = match throttle.blocked(&[&login_key, &client_key]) {
        Some(wait) => Some(wait),
        None => lattice_blocked(engine, &[&login_key, &client_key]).await,
    };
    if let Some(wait) = blocked {
        warn!(%client, "🚫 Sign-in refused for '{}' from {}: too many failed attempts.", login, client);
        engine
            .record_audit(AuditEvent::new("-", "auth.login", login.trim()).outcome("denied").client(client).details(serde_json::json!({ "reason": "throttled" })))
            .await;
        return Err(EngineError::RateLimited(
            format!("Too many failed sign-ins. Try again in {} minute(s).", wait.as_secs().div_ceil(60).max(1)),
            wait.as_secs().max(1),
        )
        .into());
    }

    let found = if login.len() <= 64 && password.len() <= 1024 { users::find_for_login(engine, login).await? } else { None };
    let dummy = DUMMY_HASH.get_or_init(|| crate::crypt::create_hash(&URL_SAFE_NO_PAD.encode(random_bytes(16))));
    let password_ok = match &found {
        Some((_, user)) => verify_hash(password, &user.password_hash),
        None => {
            // Same cost as a real check, so unknown logins can't be detected by timing.
            let _ = verify_hash(password, dummy);
            false
        }
    };
    let (user_id, user) = match found {
        Some(found) if password_ok => found,
        _ => {
            throttle.fail(&[&login_key, &client_key]);
            share_throttle(engine, &[&login_key, &client_key], &[]).await;
            warn!(%client, "🚫 Failed sign-in for '{}' from {}.", login, client);
            engine
                .record_audit(AuditEvent::new("-", "auth.login", login.trim()).outcome("failed").client(client).details(serde_json::json!({ "reason": "bad_credentials" })))
                .await;
            return Err(unauthorized("Invalid login or password."));
        }
    };
    if user.is_locked {
        warn!(%client, "🚫 Sign-in to locked account '{}' from {}.", user.login, client);
        engine
            .record_audit(AuditEvent::new("-", "auth.login", &user.login).outcome("denied").client(client).details(serde_json::json!({ "reason": "locked" })))
            .await;
        return Err(unauthorized("This account is locked. Ask an administrator to unlock it."));
    }
    if user.password_expiration > 0 && user.password_expiration <= jiff::Timestamp::now().as_second() {
        return Err(unauthorized("This password has expired. Ask an administrator to reset it."));
    }
    // A one-time password: asked for before the one-time code, so the code isn't used up
    // by a sign-in that can't finish (codes work once).
    let new_password = new_password.filter(|p| !p.is_empty());
    let new_hash = if user.password_change_required {
        let Some(new) = new_password else {
            return Err(EngineError::PasswordChangeRequired("This password works once: choose a new one to finish signing in.".into()).into());
        };
        users::validate_new_password(new, &user.login)?;
        if verify_hash(new, &user.password_hash) {
            return Err(EngineError::Invalid("Choose a password different from the one you signed in with.".into()).into());
        }
        Some(crate::crypt::create_hash(new))
    } else {
        None
    };
    if user.use_mfa && user.mfa_secret.is_some() {
        let Some(code) = code.map(str::trim).filter(|c| !c.is_empty()) else {
            return Err(EngineError::MfaRequired("Enter the code from your authenticator app (or a backup code).".into()).into());
        };
        if !users::verify_sign_in_code(engine, user_id, code).await? {
            throttle.fail(&[&login_key, &client_key]);
            share_throttle(engine, &[&login_key, &client_key], &[]).await;
            warn!(%client, "🚫 Wrong one-time code for '{}' from {}.", user.login, client);
            engine
                .record_audit(AuditEvent::new("-", "auth.login", &user.login).outcome("failed").client(client).details(serde_json::json!({ "reason": "bad_mfa_code" })))
                .await;
            return Err(EngineError::MfaRequired("That code isn't valid. Try the current code from your authenticator app.".into()).into());
        }
    }
    throttle.succeed(&login_key);
    share_throttle(engine, &[], &[&login_key]).await;

    if let Some(new_hash) = new_hash {
        let changed = if engine.is_writable() {
            users::complete_required_password_change(engine, &user_id.to_string(), &user.password_hash, &new_hash).await?
        } else {
            let body = serde_json::json!({ "user": user_id.to_string(), "old_hash": user.password_hash, "new_hash": new_hash });
            let answer = crate::replication::post_to_overseer_for(engine, "/lattice/first-password", &body, std::time::Duration::from_secs(10))
                .await
                .map_err(|e| EngineError::Unavailable(format!("Couldn't reach the Overseer to set the new password: {:#}. Try again shortly.", e)))?;
            serde_json::from_slice::<serde_json::Value>(&answer).ok().is_some_and(|v| v["changed"] == true)
        };
        if !changed {
            return Err(EngineError::Conflict("The password was changed in the meantime. Sign in with the current one.".into()).into());
        }
        engine
            .record_audit(AuditEvent::new(&user.login, "auth.password_change", &user.login).client(client).details(serde_json::json!({ "required": true })))
            .await;
    }

    let (token, claims) = issue_session(&engine.config.session_key()?, &user_id.to_string(), engine.live().session_hours);
    info!(%client, "🔓 '{}' signed in from {}.", user.login, client);
    engine.record_audit(AuditEvent::new(&user.login, "auth.login", &user.login).client(client)).await;
    if engine.is_writable() {
        if let Err(e) = users::record_login(engine, user_id, client).await {
            warn!("⚠️ Couldn't record the sign-in time for '{}': {:#}", user.login, e);
        }
    }
    let definitions = users::role_definitions(engine).await?;
    Ok(SignIn {
        token,
        principal: Principal::new(
            user_id.to_string(),
            user.login,
            user.email_address,
            user.roles,
            Credential::Session { session_id: claims.sid.clone(), expires_at: claims.exp },
            &definitions,
        )
        .with_attributes(user.attributes),
        claims,
    })
}

/// Revoke one session (sign out). On a replica the Overseer records it.
pub async fn revoke_session(engine: &HexDBEngine, session_id: &str, expires_at: i64) -> Result<()> {
    let id = Ulid::from_string(session_id).map_err(|_| EngineError::Invalid("bad session ID".into()))?;
    let ttl = Some(expires_at.saturating_mul(1000));
    engine
        .put_system_document(REVOKED_SESSIONS_TESSELLATION, id, serde_json::json!({ "revoked": jiff::Timestamp::now().as_second() }), ttl)
        .await
}

// ---------------------------------------------------------------------------
// Sign-in throttling
// ---------------------------------------------------------------------------

/// The `_login_failures` document for a throttle key (a hash, so logins and
/// addresses aren't stored in the clear).
fn throttle_id(key: &str) -> Ulid {
    let hash = blake3::derive_key("HexDB 2026 sign-in throttle v1", key.as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().unwrap()))
}

/// How long until any of these keys may try again, by the lattice-wide record.
/// Before re-checking a signed-in user's password or one-time code (changing
/// the password, turning MFA off, new backup codes): refuse while that login
/// or client is locked out, as sign-in does, so a stolen session or API key
/// can't be used to guess the password or code.
pub async fn check_reauth(engine: &HexDBEngine, login: &str, client: &str) -> Result<()> {
    let login_key = format!("login:{}", login.trim().to_ascii_lowercase());
    let client_key = format!("client:{}", client_bucket(client));
    let blocked = match engine.login_throttle.blocked(&[&login_key, &client_key]) {
        Some(wait) => Some(wait),
        None => lattice_blocked(engine, &[&login_key, &client_key]).await,
    };
    match blocked {
        Some(wait) => Err(EngineError::RateLimited(
            format!("Too many wrong passwords or codes. Try again in {} minute(s).", wait.as_secs().div_ceil(60).max(1)),
            wait.as_secs().max(1),
        )
        .into()),
        None => Ok(()),
    }
}

/// Count a wrong password or code given to a signed-in user's re-check.
pub async fn reauth_failed(engine: &HexDBEngine, login: &str, client: &str, action: &str) {
    let login_key = format!("login:{}", login.trim().to_ascii_lowercase());
    let client_key = format!("client:{}", client_bucket(client));
    engine.login_throttle.fail(&[&login_key, &client_key]);
    share_throttle(engine, &[&login_key, &client_key], &[]).await;
    warn!(%client, "🚫 Wrong password or code for '{}' ({}) from {}.", login, action, client);
    engine
        .record_audit(AuditEvent::new(login, action, login).outcome("failed").client(client).details(serde_json::json!({ "reason": "bad_credentials" })))
        .await;
}

pub(crate) async fn lattice_blocked(engine: &HexDBEngine, keys: &[&str]) -> Option<Duration> {
    if !engine.tessellation_exists(THROTTLE_TESSELLATION) {
        return None;
    }
    let window_ms = engine.login_throttle.window.as_millis() as i64;
    let max = engine.login_throttle.max_failures;
    let now = jiff::Timestamp::now().as_millisecond();
    let mut wait: Option<Duration> = None;
    for key in keys {
        let Ok(Some(doc)) = engine.get_system_document(THROTTLE_TESSELLATION, throttle_id(key)).await else { continue };
        let mut times: Vec<i64> = doc.data_json()["failures"].as_array().map(|a| a.iter().filter_map(|t| t.as_i64()).collect()).unwrap_or_default();
        times.retain(|t| now - t < window_ms);
        times.sort_unstable();
        if times.len() >= max {
            let until = times[times.len() - max] + window_ms;
            let remaining = Duration::from_millis((until - now).max(1000) as u64);
            wait = Some(wait.map_or(remaining, |w| w.max(remaining)));
        }
    }
    wait
}

/// Record failures (and clear keys after a success) lattice-wide. Runs on the
/// Overseer; replicas forward to it. Never fails the sign-in.
pub(crate) async fn share_throttle(engine: &HexDBEngine, fail: &[&str], clear: &[&str]) {
    let result = if engine.is_writable() {
        record_throttle(engine, fail, clear).await
    } else {
        // A cleared key that was never recorded needs no round trip.
        let clear: Vec<&str> = if engine.tessellation_exists(THROTTLE_TESSELLATION) {
            let mut wanted = Vec::new();
            for key in clear {
                if matches!(engine.get_system_document(THROTTLE_TESSELLATION, throttle_id(key)).await, Ok(Some(_))) {
                    wanted.push(*key);
                }
            }
            wanted
        } else {
            Vec::new()
        };
        if fail.is_empty() && clear.is_empty() {
            return;
        }
        let body = serde_json::json!({ "fail": fail, "clear": clear });
        tokio::time::timeout(Duration::from_secs(2), crate::replication::post_to_overseer(engine, "/lattice/throttle", &body))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")))
    };
    if let Err(e) = result {
        warn!("⚠️ Couldn't share sign-in failures with the lattice: {:#}", e);
    }
}

/// Apply failures and clears to `_login_failures` (on the Overseer).
pub async fn record_throttle(engine: &HexDBEngine, fail: &[&str], clear: &[&str]) -> Result<()> {
    // Read-modify-write; concurrent failures must not overwrite each other.
    let _lock = engine.users_lock.lock().await;
    let window_ms = engine.login_throttle.window.as_millis() as i64;
    let cap = engine.login_throttle.max_failures * 4;
    let now = jiff::Timestamp::now().as_millisecond();
    for key in fail {
        let id = throttle_id(key);
        let mut times: Vec<i64> = match engine.get_system_document(THROTTLE_TESSELLATION, id).await? {
            Some(doc) => doc.data_json()["failures"].as_array().map(|a| a.iter().filter_map(|t| t.as_i64()).collect()).unwrap_or_default(),
            None => Vec::new(),
        };
        times.retain(|t| now - t < window_ms);
        times.push(now);
        times.sort_unstable();
        let skip = times.len().saturating_sub(cap);
        let times: Vec<i64> = times.into_iter().skip(skip).collect();
        engine
            .put_system_document(THROTTLE_TESSELLATION, id, serde_json::json!({ "failures": times }), Some(now + window_ms))
            .await?;
    }
    for key in clear {
        let id = throttle_id(key);
        if engine.get_system_document(THROTTLE_TESSELLATION, id).await?.is_some() {
            engine.delete_system_document(THROTTLE_TESSELLATION, id).await?;
        }
    }
    Ok(())
}

/// Failed sign-ins per key (a login or a client address), in memory.
pub struct LoginThrottle {
    pub(crate) max_failures: usize,
    pub(crate) window: Duration,
    failures: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl LoginThrottle {
    pub fn new(max_failures: u32, window_minutes: u64) -> Self {
        LoginThrottle {
            max_failures: max_failures.max(1) as usize,
            window: Duration::from_secs(window_minutes.max(1) * 60),
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// How long until any of these keys may try again, if one is blocked.
    pub fn blocked(&self, keys: &[&str]) -> Option<Duration> {
        let now = Instant::now();
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let mut wait = None;
        for key in keys {
            if let Some(times) = failures.get_mut(*key) {
                while times.front().is_some_and(|t| now.duration_since(*t) >= self.window) {
                    times.pop_front();
                }
                if times.len() >= self.max_failures {
                    let until = times[times.len() - self.max_failures] + self.window;
                    let remaining = until.saturating_duration_since(now);
                    wait = Some(wait.map_or(remaining, |w: Duration| w.max(remaining)));
                }
            }
        }
        wait
    }

    pub fn fail(&self, keys: &[&str]) {
        let now = Instant::now();
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        // Bound memory: forget keys whose failures have all aged out.
        if failures.len() > 100_000 {
            failures.retain(|_, times| times.back().is_some_and(|t| now.duration_since(*t) < self.window));
        }
        for key in keys {
            let times = failures.entry(key.to_string()).or_default();
            times.push_back(now);
            while times.len() > self.max_failures * 4 {
                times.pop_front();
            }
        }
    }

    /// A successful sign-in clears that login's failures (not the address's).
    pub fn succeed(&self, key: &str) {
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_clients_are_throttled_per_64() {
        assert_eq!(client_bucket("203.0.113.9"), "203.0.113.9");
        assert_eq!(client_bucket("2001:db8:1:2:aaaa::1"), client_bucket("2001:db8:1:2:ffff::9"), "one /64");
        assert_ne!(client_bucket("2001:db8:1:2::1"), client_bucket("2001:db8:1:3::1"));
        assert_eq!(client_bucket("::ffff:203.0.113.9"), "203.0.113.9");
        assert_eq!(client_bucket("unknown"), "unknown");
    }

    fn principal_with(roles: &[(&str, &[&str])], definitions: &RoleDefinitions) -> Principal {
        Principal::new(
            "u".into(),
            "u".into(),
            "u@x".into(),
            roles
                .iter()
                .map(|(name, tess)| RoleGrant { name: name.to_string(), tessellations: tess.iter().map(|p| p.to_string()).collect() })
                .collect(),
            Credential::ApiKey { key_id: "k".into() },
            definitions,
        )
    }

    fn principal(roles: &[(&str, &[&str])]) -> Principal {
        principal_with(roles, &RoleDefinitions::builtin())
    }

    #[test]
    fn custom_roles_grant_their_permission_sets() {
        use Permission::*;
        let mut defs = RoleDefinitions::builtin();
        defs.0.insert("appender".into(), RoleRules { permissions: vec![Action::Write], restrictions: Default::default() });
        defs.0.insert("watcher".into(), RoleRules { permissions: vec![Action::Status, Action::Logs, Action::Read], restrictions: Default::default() });
        let p = principal_with(&[("appender", &["events"]), ("watcher", &["metrics"])], &defs);
        assert!(p.can(Write, "events") && !p.can(Read, "events"), "exactly the set: write without read");
        assert!(p.can(Read, "metrics") && !p.can(Write, "metrics"));
        assert!(p.has(Action::Status) && p.has(Action::Logs));
        assert!(!p.has(Action::Audit) && !p.has(Action::Maintenance) && !p.is_admin());
        assert!(!p.has(Action::Read), "scoped permissions aren't global");
        assert!(p.require_action(Action::Plugins).is_err());
        assert_eq!(p.global_permissions(), vec![Action::Status, Action::Logs]);

        let operator = principal(&[("operator", &[])]);
        assert!(operator.has(Action::Maintenance) && operator.has(Action::Logs) && !operator.can(Read, "x"));
        let auditor = principal(&[("auditor", &[])]);
        assert!(auditor.has(Action::Audit) && !auditor.has(Action::Logs));
        let admin = principal(&[("admin", &[])]);
        assert_eq!(
            admin.global_permissions(),
            vec![Action::Status, Action::Logs, Action::Audit, Action::Plugins, Action::Maintenance, Action::Admin, Action::Ai, Action::Chat, Action::Share, Action::Integrations]
        );
    }

    #[test]
    fn roles_grant_exactly_their_permissions() {
        use Permission::*;
        let reader = principal(&[("reader", &["articles"])]);
        assert!(reader.can(Read, "articles"));
        assert!(!reader.can(Write, "articles"));
        assert!(!reader.can(Read, "orders"));

        let writer = principal(&[("writer", &["*"])]);
        assert!(writer.can(Read, "orders") && writer.can(Write, "orders"));
        assert!(!writer.can(Manage, "orders"));

        let owner = principal(&[("owner", &["orders"]), ("reader", &["articles"])]);
        assert!(owner.can(Manage, "orders") && owner.can(Write, "orders"));
        assert!(owner.can(Read, "articles") && !owner.can(Write, "articles"));

        let admin = principal(&[("admin", &[])]);
        assert!(admin.can(Manage, "anything") && admin.is_admin());
        assert!(!owner.is_admin());

        let nobody = principal(&[("custom", &["*"]), ("reader", &[])]);
        assert!(!nobody.can(Read, "articles"), "unknown roles and empty grants give nothing");
        assert!(nobody.require(Read, "x").is_err());
        assert!(nobody.require_admin().is_err());
    }

    #[test]
    fn session_tokens_are_signed_and_expire() {
        let key = [5u8; 32];
        let (token, claims) = issue_session(&key, "user-1", 1);
        assert_eq!(verify_session(&key, &token), Some(claims.clone()));
        assert!(verify_session(&[6u8; 32], &token).is_none(), "another key");

        // Tampering with the payload breaks the signature.
        let (signed, sig) = token.rsplit_once('.').unwrap();
        let forged_claims = SessionClaims { sub: "admin".into(), ..claims.clone() };
        let forged = format!("{}{}.{}", SESSION_PREFIX, URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged_claims).unwrap()), sig);
        assert!(verify_session(&key, &forged).is_none());
        assert!(verify_session(&key, &format!("{}.{}", signed, "AAAA")).is_none());
        assert!(verify_session(&key, "hxs.garbage").is_none());
        assert!(verify_session(&key, "").is_none());

        // An expired (but correctly signed) token is refused.
        let expired = SessionClaims { exp: jiff::Timestamp::now().as_second() - 1, ..claims };
        let payload = format!("{}{}", SESSION_PREFIX, URL_SAFE_NO_PAD.encode(serde_json::to_vec(&expired).unwrap()));
        let token = format!("{}.{}", payload, URL_SAFE_NO_PAD.encode(mac(&key, payload.as_bytes()).as_bytes()));
        assert!(verify_session(&key, &token).is_none());
    }

    #[test]
    fn api_keys_parse_strictly() {
        let id = Ulid::generate();
        let secret = "a".repeat(43);
        assert_eq!(split_api_key(&format!("hxk_{}_{}", id, secret)).map(|(i, _)| i), Some(id));
        assert!(split_api_key(&format!("hxk_{}_short", id)).is_none());
        assert!(split_api_key(&format!("hxk_notaulid_{}", secret)).is_none());
        assert!(split_api_key(&format!("{}_{}", id, secret)).is_none());
    }

    #[test]
    fn throttle_blocks_after_repeated_failures() {
        let t = LoginThrottle::new(3, 15);
        for _ in 0..2 {
            t.fail(&["login:ada", "client:1.2.3.4"]);
        }
        assert!(t.blocked(&["login:ada"]).is_none());
        t.fail(&["login:ada", "client:1.2.3.4"]);
        assert!(t.blocked(&["login:ada"]).is_some());
        assert!(t.blocked(&["login:bo", "client:1.2.3.4"]).is_some(), "the address is blocked too");
        assert!(t.blocked(&["login:bo", "client:5.6.7.8"]).is_none());
        t.succeed("login:ada");
        assert!(t.blocked(&["login:ada"]).is_none());
    }
}
