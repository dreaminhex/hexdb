// HexDB Core MCP client: connections and their credentials
//
// A connection is an administrator's choice of server and who may use it. It holds no
// credential. Credentials are separate records ("grants"), one per connection and user,
// or one shared by everyone the connection allows. A service account is always shared.
//
//   sealed      A credential is encrypted with the lattice key, bound to its connection,
//               its user and the connection's address: moved to another record, or left
//               behind when an address changes, it can't be opened.
//   write-only  It's accepted and never returned: not by the API, not in an error, a
//               log or the audit trail. Reads say only whether there is one, its kind,
//               version and state.
//   one hex     Only partition zero's Overseer opens one (`may_open_credentials`). Every
//               hex holds the sealed records through replication, the Oracle included,
//               and every hex has the lattice key: this is a rule in this code, not
//               cryptographic isolation.
//   restore     A restored or cloned lattice starts with its connections off and its
//               credentials unusable until each is entered again.
//
// A service account's short-lived access tokens stay in the Overseer's memory.

use super::{token, Connection, Failure, Limits, Target};
use crate::auth::{Action, Principal};
use crate::document::{infer_fields_from_json, Document};
use crate::engine::{EngineError, HexDBEngine};
use crate::lattice_config::Secret;
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::Url;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ulid::Ulid;
use zeroize::Zeroizing;

pub const CONNECTIONS_TESSELLATION: &str = "_integrations_mcp_connections";
pub const GRANTS_TESSELLATION: &str = "_integrations_mcp_grants";
/// The lattice setting that allows any of this to reach the network.
pub const ENABLED: &str = "integrations.mcp.enabled";
/// The provider for a server that isn't in the catalog.
pub const CUSTOM: &str = "custom";
/// Whose grant a shared credential is.
const SHARED: &str = "*";
const MAX_SECRET: usize = 16 * 1024;
const MAX_ROLES: usize = 50;
/// A token this close to its end isn't used.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// How a server knows who's asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    /// It doesn't ask.
    None,
    /// A token, sent as it is.
    Bearer,
    /// A service account's ID and secret, exchanged for short-lived tokens.
    ClientCredentials,
}

/// A server HexDB knows.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,
    pub endpoint: &'static str,
    pub auth: &'static [AuthKind],
    /// Where a service account's ID and secret go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_url: Option<&'static str>,
    pub docs: &'static str,
}

/// The catalog. The providers that need a person's sign-in follow with OAuth.
pub const PROVIDERS: &[Provider] = &[
    Provider {
        id: "microsoft-learn",
        name: "Microsoft Learn",
        endpoint: "https://learn.microsoft.com/api/mcp",
        auth: &[AuthKind::None],
        token_url: None,
        docs: "https://learn.microsoft.com/en-us/training/support/mcp",
    },
    Provider {
        id: "github",
        name: "GitHub",
        endpoint: "https://api.githubcopilot.com/mcp/",
        auth: &[AuthKind::Bearer],
        token_url: None,
        docs: "https://github.com/github/github-mcp-server",
    },
    Provider {
        id: "atlassian",
        name: "Atlassian",
        endpoint: "https://mcp.atlassian.com/v2/mcp",
        auth: &[AuthKind::ClientCredentials],
        token_url: Some("https://auth.atlassian.com/oauth/token"),
        docs: "https://support.atlassian.com/atlassian-ai-gateway/docs/authenticate-with-a-service-account/",
    },
];

fn provider(id: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.id == id)
}

/// A connection, as administrators and integration operators see it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnection {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub endpoint: String,
    pub auth: AuthKind,
    /// Roles whose users may use it (administrators always may).
    pub roles: Vec<String>,
    pub enabled: bool,
    pub revision: u64,
    pub created: i64,
    pub updated: i64,
    #[serde(default)]
    pub last_test: Option<LastTest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastTest {
    pub at: i64,
    pub ok: bool,
    pub code: Option<String>,
}

/// A connection to create. It starts disabled.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMcpConnection {
    pub id: String,
    pub provider: String,
    pub label: String,
    /// For `custom` only; a catalog provider's address is fixed.
    #[serde(default)]
    pub endpoint: Option<String>,
    pub auth: AuthKind,
    #[serde(default)]
    pub roles: Vec<String>,
}

/// What to change, and the revision it was read at.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConnectionChange {
    pub revision: u64,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub roles: Option<Vec<String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// A credential to store. No `Debug`: it holds the secret itself.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMcpCredential {
    pub kind: AuthKind,
    /// For everyone the connection allows (administrators only). Otherwise the caller's own.
    #[serde(default)]
    pub shared: bool,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantState {
    Connected,
    /// It must be entered again: the lattice was restored.
    ReconnectNeeded,
}

/// A stored credential, as far as anyone may see it.
#[derive(Debug, Clone, Serialize)]
pub struct McpGrant {
    pub shared: bool,
    /// Whose it is, unless it's shared.
    pub user_id: Option<String>,
    pub kind: AuthKind,
    pub version: u64,
    pub state: GrantState,
    pub updated: i64,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredConnection {
    connection: McpConnection,
    /// Fixed at creation, so a connection made again under an old ID can't open old credentials.
    namespace: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredGrant {
    connection_id: String,
    user_id: String,
    kind: AuthKind,
    version: u64,
    state: GrantState,
    created: i64,
    updated: i64,
    sealed: String,
}

impl StoredGrant {
    fn view(&self) -> McpGrant {
        let shared = self.user_id == SHARED;
        McpGrant { shared, user_id: (!shared).then(|| self.user_id.clone()), kind: self.kind, version: self.version, state: self.state, updated: self.updated }
    }

    fn doc_id(&self) -> Ulid {
        grant_id(&self.connection_id, &self.user_id)
    }
}

/// What's inside a sealed credential.
#[derive(Serialize, Deserialize)]
struct SecretParts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
}

/// An access token, and the sealed credential it was exchanged for.
struct AccessToken {
    sealed: String,
    token: Secret,
    until: Instant,
}

type TokenSlot = Arc<tokio::sync::Mutex<Option<AccessToken>>>;

/// Service accounts' access tokens on this hex, by grant. Each has a lock of its own, so
/// one slow provider holds up nobody else.
#[derive(Default)]
pub struct AccessTokens(Mutex<HashMap<Ulid, TokenSlot>>);

impl AccessTokens {
    fn slot(&self, grant: Ulid) -> TokenSlot {
        self.0.lock().unwrap().entry(grant).or_default().clone()
    }

    fn forget(&self, grant: Ulid) {
        self.0.lock().unwrap().remove(&grant);
    }
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    EngineError::Invalid(message.into()).into()
}

fn not_found() -> anyhow::Error {
    EngineError::NotFound("MCP connection not found.".into()).into()
}

fn hashed_id(kind: &str, parts: &[&str]) -> Ulid {
    let hash = blake3::derive_key("HexDB 2026 MCP client id v1", format!("{kind}\0{}", parts.join("\0")).as_bytes());
    Ulid::from(u128::from_be_bytes(hash[..16].try_into().expect("16 bytes")))
}

fn connection_id(id: &str) -> Ulid {
    hashed_id("connection", &[id])
}

fn grant_id(connection: &str, user: &str) -> Ulid {
    hashed_id("grant", &[connection, user])
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn read<T: DeserializeOwned>(doc: &Document) -> Result<T> {
    serde_json::from_value(doc.data_json()).map_err(|_| invalid("A stored MCP connection is unreadable."))
}

fn document(tessellation: &str, id: Ulid, value: &impl Serialize) -> Result<Document> {
    Ok(Document { id, tessellation: tessellation.into(), data: infer_fields_from_json(&serde_json::to_value(value)?), ttl: None })
}

fn check_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)) {
        bail!(invalid("A connection ID is 1 to 64 letters, digits, dots, dashes or underscores."));
    }
    Ok(())
}

fn check_label(label: &str) -> Result<()> {
    if label.trim().is_empty() || label.chars().count() > 100 || label.chars().any(char::is_control) {
        bail!(invalid("A connection's label is 1 to 100 characters."));
    }
    Ok(())
}

fn check_roles(roles: &[String]) -> Result<()> {
    let unique: BTreeSet<&String> = roles.iter().collect();
    if roles.len() > MAX_ROLES || unique.len() != roles.len() || roles.iter().any(|r| r.is_empty() || r.len() > 128) {
        bail!(invalid("Give up to 50 different role names."));
    }
    Ok(())
}

/// A custom server's address. The network's answer is checked again on every call.
fn check_endpoint(endpoint: &str, private_networks: bool) -> Result<String> {
    let bad = || invalid("A server's address is an https URL, without credentials or a fragment.");
    let url = Url::parse(endpoint.trim()).map_err(|_| bad())?;
    let scheme_ok = url.scheme() == "https" || (private_networks && url.scheme() == "http");
    if !scheme_ok || url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() || endpoint.len() > 2_000 {
        bail!(bad());
    }
    Ok(url.to_string())
}

/// The parts a kind of credential needs, and no others.
fn secret_parts(new: NewMcpCredential) -> Result<SecretParts> {
    let ok = |s: &Option<String>| s.as_ref().is_some_and(|s| !s.is_empty() && s.len() <= MAX_SECRET && s.bytes().all(|c| c.is_ascii_graphic()));
    let NewMcpCredential { kind, token, client_id, client_secret, .. } = new;
    let fits = match kind {
        AuthKind::None => false,
        AuthKind::Bearer => ok(&token) && client_id.is_none() && client_secret.is_none(),
        AuthKind::ClientCredentials => token.is_none() && ok(&client_id) && ok(&client_secret),
    };
    if !fits {
        // Says nothing about which part, or what was in it.
        bail!(invalid("A bearer credential needs 'token'; a client_credentials one needs 'client_id' and 'client_secret'. Each is one word of printable characters."));
    }
    Ok(SecretParts { token, client_id, client_secret })
}

/// What a sealed credential is bound to.
fn binding(connection: &StoredConnection, user_id: &str) -> Vec<u8> {
    json!(["hexdb-mcp-credential", connection.namespace, connection.connection.endpoint, user_id]).to_string().into_bytes()
}

fn recovery(failure: &Failure) -> Option<&'static str> {
    Some(match failure {
        Failure::Blocked => "The server's address isn't allowed, or it answered with a redirect, which HexDB doesn't follow.",
        Failure::Reauthorize => "The credential is missing, or the provider refused it (wrong, revoked or expired). Enter it again.",
        Failure::Denied => "The provider accepted the credential but doesn't allow this. Check its scopes and what it may access.",
        Failure::Throttled(_) => "The provider is limiting requests. Try again later.",
        Failure::Timeout | Failure::Unavailable(_) => "The provider couldn't be reached or didn't answer in time.",
        Failure::UnsupportedVersion => "The server speaks no MCP revision HexDB supports.",
        _ => "The server's answer wasn't valid MCP.",
    })
}

impl HexDBEngine {
    async fn mcp_records<T: DeserializeOwned>(&self, tessellation: &str) -> Result<Vec<T>> {
        if !self.tessellation_exists(tessellation) {
            return Ok(Vec::new());
        }
        self.list_documents(tessellation, None, usize::MAX).await?.documents.iter().map(read).collect()
    }

    async fn stored_mcp_connection(&self, id: &str) -> Result<Option<StoredConnection>> {
        self.get_system_document(CONNECTIONS_TESSELLATION, connection_id(id)).await?.as_ref().map(read).transpose()
    }

    async fn stored_mcp_grant(&self, connection: &str, user: &str) -> Result<Option<StoredGrant>> {
        self.get_system_document(GRANTS_TESSELLATION, grant_id(connection, user)).await?.as_ref().map(read).transpose()
    }

    async fn mcp_grants_where(&self, keep: impl Fn(&StoredGrant) -> bool) -> Result<Vec<StoredGrant>> {
        Ok(self.mcp_records::<StoredGrant>(GRANTS_TESSELLATION).await?.into_iter().filter(keep).collect())
    }

    pub async fn list_mcp_connections(&self, actor: &Principal) -> Result<Vec<McpConnection>> {
        actor.require_action(Action::Integrations)?;
        let mut list: Vec<McpConnection> = self.mcp_records::<StoredConnection>(CONNECTIONS_TESSELLATION).await?.into_iter().map(|s| s.connection).collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    pub async fn get_mcp_connection(&self, id: &str, actor: &Principal) -> Result<McpConnection> {
        actor.require_action(Action::Integrations)?;
        Ok(self.stored_mcp_connection(id).await?.ok_or_else(not_found)?.connection)
    }

    /// The credentials stored for a connection: every one for an administrator, or the
    /// caller's own.
    pub async fn list_mcp_grants(&self, id: &str, actor: &Principal) -> Result<Vec<McpGrant>> {
        let mut grants = self.mcp_grants_where(|g| g.connection_id == id && (actor.is_admin() || g.user_id == actor.user_id)).await?;
        grants.sort_by(|a, b| a.user_id.cmp(&b.user_id));
        Ok(grants.iter().map(StoredGrant::view).collect())
    }

    pub async fn create_mcp_connection(&self, new: NewMcpConnection, actor: &Principal) -> Result<McpConnection> {
        actor.require_admin()?;
        self.ensure_writable()?;
        check_id(&new.id)?;
        check_label(&new.label)?;
        check_roles(&new.roles)?;
        let (endpoint, kinds) = match (provider(&new.provider), new.endpoint) {
            (Some(provider), None) => (provider.endpoint.to_string(), provider.auth),
            (Some(_), Some(_)) => bail!(invalid("A catalog provider's address is fixed. Use the provider 'custom' for another server.")),
            (None, Some(endpoint)) if new.provider == CUSTOM => (check_endpoint(&endpoint, self.config.integrations.private_networks)?, &[AuthKind::None, AuthKind::Bearer][..]),
            (None, None) if new.provider == CUSTOM => bail!(invalid("A custom server needs an address ('endpoint').")),
            _ => bail!(invalid("Unknown MCP provider.")),
        };
        if !kinds.contains(&new.auth) {
            bail!(invalid("This provider doesn't support that kind of authentication."));
        }
        let _lock = self.integrations_lock.lock().await;
        if self.stored_mcp_connection(&new.id).await?.is_some() {
            bail!(EngineError::Conflict("An MCP connection with that ID already exists.".into()));
        }
        let now = now_ms();
        let connection = McpConnection {
            id: new.id,
            provider: new.provider,
            label: new.label,
            endpoint,
            auth: new.auth,
            roles: new.roles,
            enabled: false,
            revision: 1,
            created: now,
            updated: now,
            last_test: None,
        };
        let stored = StoredConnection { connection: connection.clone(), namespace: Ulid::generate().to_string() };
        self.commit_system(vec![document(CONNECTIONS_TESSELLATION, connection_id(&connection.id), &stored)?], Vec::new()).await?;
        self.audit(&actor.login, "integration.mcp.connection.create", &connection.id, json!({ "provider": connection.provider, "roles": connection.roles })).await;
        Ok(connection)
    }

    /// Change a connection. An integration operator may only turn one off. A new address
    /// turns it off and deletes its credentials: they were given for the old one.
    pub async fn update_mcp_connection(&self, id: &str, change: McpConnectionChange, actor: &Principal) -> Result<McpConnection> {
        actor.require_action(Action::Integrations)?;
        if change.label.is_some() || change.endpoint.is_some() || change.roles.is_some() || change.enabled == Some(true) {
            actor.require_admin()?;
        }
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let mut stored = self.stored_mcp_connection(id).await?.ok_or_else(not_found)?;
        let connection = &mut stored.connection;
        if connection.revision != change.revision {
            bail!(EngineError::Conflict(format!("The connection has changed since (it's at revision {}); read it again.", connection.revision)));
        }
        if let Some(label) = change.label {
            check_label(&label)?;
            connection.label = label;
        }
        if let Some(roles) = change.roles {
            check_roles(&roles)?;
            connection.roles = roles;
        }
        if let Some(enabled) = change.enabled {
            connection.enabled = enabled;
        }
        let mut deletes = Vec::new();
        if let Some(endpoint) = change.endpoint {
            if connection.provider != CUSTOM {
                bail!(invalid("A catalog provider's address is fixed. Use the provider 'custom' for another server."));
            }
            let endpoint = check_endpoint(&endpoint, self.config.integrations.private_networks)?;
            if endpoint != connection.endpoint {
                connection.endpoint = endpoint;
                connection.enabled = false;
                connection.last_test = None;
                deletes = self.mcp_grants_where(|g| g.connection_id == id).await?.iter().map(StoredGrant::doc_id).collect();
            }
        }
        connection.revision += 1;
        connection.updated = now_ms();
        let connection = connection.clone();
        let removed = deletes.len();
        self.commit_system(vec![document(CONNECTIONS_TESSELLATION, connection_id(id), &stored)?], self.mcp_grant_deletes(&deletes)).await?;
        let details = json!({ "revision": connection.revision, "enabled": connection.enabled, "roles": connection.roles, "credentials_removed": removed });
        self.audit(&actor.login, "integration.mcp.connection.update", id, details).await;
        Ok(connection)
    }

    /// Delete a connection and every credential stored for it.
    pub async fn delete_mcp_connection(&self, id: &str, actor: &Principal) -> Result<()> {
        actor.require_admin()?;
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        self.stored_mcp_connection(id).await?.ok_or_else(not_found)?;
        let grants: Vec<Ulid> = self.mcp_grants_where(|g| g.connection_id == id).await?.iter().map(StoredGrant::doc_id).collect();
        let mut deletes = self.mcp_grant_deletes(&grants);
        deletes.push((CONNECTIONS_TESSELLATION.into(), connection_id(id)));
        self.commit_system(Vec::new(), deletes).await?;
        self.audit(&actor.login, "integration.mcp.connection.delete", id, json!({ "credentials_removed": grants.len() })).await;
        Ok(())
    }

    /// Deletes for these grants, whose access tokens are forgotten too.
    fn mcp_grant_deletes(&self, grants: &[Ulid]) -> Vec<(String, Ulid)> {
        grants
            .iter()
            .map(|id| {
                self.mcp_tokens.forget(*id);
                (GRANTS_TESSELLATION.to_string(), *id)
            })
            .collect()
    }

    /// The connection, if this user may use it. Someone who may not learns nothing about it.
    async fn mcp_connection_for(&self, id: &str, actor: &Principal) -> Result<StoredConnection> {
        let stored = self.stored_mcp_connection(id).await?.ok_or_else(not_found)?;
        let allowed = actor.is_admin() || (stored.connection.enabled && actor.roles.iter().any(|r| stored.connection.roles.contains(&r.name)));
        if !allowed {
            bail!(not_found());
        }
        Ok(stored)
    }

    /// Store a credential, or replace the one there is. A replaced one is gone at once.
    pub async fn put_mcp_credential(&self, id: &str, new: NewMcpCredential, actor: &Principal) -> Result<McpGrant> {
        if new.shared || self.config.security.demo_mode {
            // Visitors of a public demo share one login: a credential of "their own" would
            // be everyone's.
            actor.require_admin()?;
        }
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let connection = self.mcp_connection_for(id, actor).await?;
        if new.kind != connection.connection.auth || new.kind == AuthKind::None {
            bail!(invalid("This connection doesn't take that kind of credential."));
        }
        if new.kind == AuthKind::ClientCredentials && !new.shared {
            bail!(invalid("A service account is shared by everyone the connection allows; say so with \"shared\": true."));
        }
        let (kind, user) = (new.kind, if new.shared { SHARED.to_string() } else { actor.user_id.clone() });
        let old = self.stored_mcp_grant(id, &user).await?;
        let plain = Zeroizing::new(serde_json::to_vec(&secret_parts(new)?)?);
        let now = now_ms();
        let grant = StoredGrant {
            connection_id: id.to_string(),
            kind,
            version: old.as_ref().map_or(1, |g| g.version + 1),
            state: GrantState::Connected,
            created: old.as_ref().map_or(now, |g| g.created),
            updated: now,
            sealed: STANDARD.encode(self.lattice_keys.seal(&plain, &binding(&connection, &user))),
            user_id: user,
        };
        self.commit_system(vec![document(GRANTS_TESSELLATION, grant.doc_id(), &grant)?], Vec::new()).await?;
        self.mcp_tokens.forget(grant.doc_id());
        let action = if old.is_some() { "integration.mcp.credential.replace" } else { "integration.mcp.credential.create" };
        self.audit(&actor.login, action, id, json!({ "shared": grant.user_id == SHARED, "kind": grant.kind, "version": grant.version })).await;
        Ok(grant.view())
    }

    /// Delete a credential here: the shared one, or the caller's own. The provider may
    /// still accept it, so it should be revoked there as well. Whoever's it is may always
    /// remove it, even once the connection no longer allows them.
    pub async fn delete_mcp_credential(&self, id: &str, shared: bool, actor: &Principal) -> Result<()> {
        if shared {
            actor.require_admin()?;
        }
        self.ensure_writable()?;
        let _lock = self.integrations_lock.lock().await;
        let user = if shared { SHARED } else { &actor.user_id };
        let grant = self.stored_mcp_grant(id, user).await?.ok_or_else(|| EngineError::NotFound("No such MCP credential.".into()))?;
        self.commit_system(Vec::new(), self.mcp_grant_deletes(&[grant.doc_id()])).await?;
        self.audit(&actor.login, "integration.mcp.credential.delete", id, json!({ "shared": shared, "version": grant.version })).await;
        Ok(())
    }

    /// A deleted user's credentials go with them.
    pub(crate) async fn forget_mcp_grants_of(&self, user_id: &str) -> Result<()> {
        let _lock = self.integrations_lock.lock().await;
        let grants: Vec<Ulid> = self.mcp_grants_where(|g| g.user_id == user_id).await?.iter().map(StoredGrant::doc_id).collect();
        if !grants.is_empty() {
            self.commit_system(Vec::new(), self.mcp_grant_deletes(&grants)).await?;
        }
        Ok(())
    }

    /// Whether this hex may open MCP credentials: partition zero's Overseer, once the data
    /// isn't a restored copy nobody has looked at. The Oracle never may (see the top of
    /// this file for what that does and doesn't protect against).
    fn may_open_credentials(&self) -> Result<()> {
        if self.is_oracle() {
            bail!(EngineError::Forbidden("The Oracle doesn't open MCP credentials; the Overseer makes these calls.".into()));
        }
        self.ensure_writable()?;
        if self.my_partition().is_some_and(|partition| partition != 0) {
            bail!(EngineError::ReadOnly("Partition zero's Overseer makes MCP calls.".into()));
        }
        if self.is_outbound_dispatch_held() {
            bail!(EngineError::Conflict("This data was restored: MCP connections are off until they're set up again.".into()));
        }
        Ok(())
    }

    /// Open a sealed credential. The only place one is.
    fn open_mcp_grant(&self, connection: &StoredConnection, grant: &StoredGrant) -> Result<std::result::Result<SecretParts, Failure>> {
        self.may_open_credentials()?;
        if grant.state != GrantState::Connected {
            return Ok(Err(Failure::Reauthorize));
        }
        let opened = STANDARD.decode(&grant.sealed).ok().and_then(|bytes| self.lattice_keys.open(&bytes, &binding(connection, &grant.user_id))).map(Zeroizing::new);
        Ok(opened.and_then(|plain| serde_json::from_slice(&plain).ok()).ok_or(Failure::Reauthorize))
    }

    /// Where a provider is called, and where its service accounts get tokens: its own
    /// addresses, or this hex's relay (`integrations.mcp_relay`).
    fn mcp_addresses(&self, connection: &McpConnection) -> Result<(Url, Option<Url>)> {
        let parse = |url: &str| Url::parse(url).map_err(|_| invalid("The MCP server's address is unusable."));
        let known = provider(&connection.provider);
        let relay = self.config.integrations.mcp_relay.trim_end_matches('/');
        if known.is_some() && !relay.is_empty() {
            let base = format!("{relay}/{}", connection.provider);
            return Ok((parse(&format!("{base}/mcp"))?, Some(parse(&format!("{base}/token"))?)));
        }
        Ok((parse(&connection.endpoint)?, known.and_then(|p| p.token_url).map(parse).transpose()?))
    }

    /// The server to call as this user, with what to show it: their own credential if they
    /// have one, or the shared one. Also that credential's version, for the audit trail.
    async fn mcp_target(&self, stored: &StoredConnection, actor: &Principal, limits: &Limits) -> Result<std::result::Result<(Target, Option<u64>), Failure>> {
        self.may_open_credentials()?;
        let connection = &stored.connection;
        let private_networks = self.config.integrations.private_networks;
        let (endpoint, token_url) = self.mcp_addresses(connection)?;
        let hosts = endpoint.host_str().map(str::to_string).into_iter().collect();
        let mut target = Target { endpoint, hosts, credential: None, private_networks };
        if connection.auth == AuthKind::None {
            return Ok(Ok((target, None)));
        }
        let own = self.stored_mcp_grant(&connection.id, &actor.user_id).await?;
        let grant = match own {
            Some(grant) => grant,
            None => match self.stored_mcp_grant(&connection.id, SHARED).await? {
                Some(grant) => grant,
                None => return Ok(Err(Failure::Reauthorize)),
            },
        };
        let parts = match self.open_mcp_grant(stored, &grant)? {
            Ok(parts) => parts,
            Err(failure) => return Ok(Err(failure)),
        };
        target.credential = match (grant.kind, parts, token_url) {
            (AuthKind::Bearer, SecretParts { token: Some(token), .. }, _) => Some(Secret::from_env(&token)),
            (AuthKind::ClientCredentials, SecretParts { client_id: Some(id), client_secret: Some(secret), .. }, Some(url)) => {
                let slot = self.mcp_tokens.slot(grant.doc_id());
                let mut slot = slot.lock().await;
                match slot.as_ref() {
                    Some(held) if held.sealed == grant.sealed && Instant::now() < held.until => Some(held.token.clone()),
                    _ => match token::client_credentials(&url, &Secret::from_env(&id), &Secret::from_env(&secret), private_networks, limits).await {
                        Ok((token, lifetime)) => {
                            let until = Instant::now() + lifetime.saturating_sub(EXPIRY_MARGIN);
                            *slot = Some(AccessToken { sealed: grant.sealed.clone(), token: token.clone(), until });
                            Some(token)
                        }
                        Err(failure) => {
                            *slot = None;
                            return Ok(Err(failure));
                        }
                    },
                }
            }
            _ => return Ok(Err(Failure::Reauthorize)),
        };
        Ok(Ok((target, Some(grant.version))))
    }

    /// Reach a connection's server with its credential and count its tools. Calls none of
    /// them. Works on a disabled connection, to check it before it's turned on.
    pub async fn test_mcp_connection(&self, id: &str, actor: &Principal) -> Result<Value> {
        actor.require_action(Action::Integrations)?;
        if self.config.security.demo_mode {
            actor.require_admin()?;
        }
        if self.config_value(ENABLED) != json!(true) {
            bail!(EngineError::Forbidden(format!("External MCP connections are off. An administrator can turn them on ({ENABLED}).")));
        }
        self.may_open_credentials()?;
        let stored = self.stored_mcp_connection(id).await?.ok_or_else(not_found)?;
        let (started, limits) = (Instant::now(), Limits::default());
        let mut version = None;
        // Outside every lock: this waits on someone else's server.
        let outcome = match self.mcp_target(&stored, actor, &limits).await? {
            Ok((target, credential_version)) => {
                version = credential_version;
                async {
                    let mut connection = Connection::open(&target, limits).await?;
                    let protocol = connection.protocol_version();
                    let listing = connection.tools().await;
                    connection.close().await;
                    Ok((protocol, listing?))
                }
                .await
            }
            Err(failure) => Err(failure),
        };
        let elapsed = started.elapsed().as_millis() as u64;
        let code = outcome.as_ref().err().map(|f| f.code().to_string());
        if outcome.as_ref().is_err_and(|f| *f == Failure::Reauthorize) {
            self.mcp_tokens.forget(grant_id(id, SHARED));
        }
        let _lock = self.integrations_lock.lock().await;
        // The result belongs to the connection as it was: not to one changed or deleted since.
        if let Some(mut now) = self.stored_mcp_connection(id).await?.filter(|now| now.namespace == stored.namespace && now.connection.endpoint == stored.connection.endpoint) {
            now.connection.last_test = Some(LastTest { at: now_ms(), ok: code.is_none(), code: code.clone() });
            self.commit_system(vec![document(CONNECTIONS_TESSELLATION, connection_id(id), &now)?], Vec::new()).await?;
        }
        self.audit(&actor.login, "integration.mcp.connection.test", id, json!({ "ok": code.is_none(), "code": code, "credential_version": version, "elapsed_ms": elapsed })).await;
        Ok(match outcome {
            Ok((protocol, listing)) => json!({ "ok": true, "code": null, "recovery": null, "protocol_version": protocol, "tools": listing.tools.len(), "tools_complete": listing.complete, "elapsed_ms": elapsed }),
            Err(failure) => json!({ "ok": false, "code": code, "recovery": recovery(&failure), "elapsed_ms": elapsed }),
        })
    }

    /// On a restored or cloned copy: every connection off, every credential to be entered
    /// again. Using a copy's tokens could sign out the lattice it was copied from. Returns
    /// the records to write, for the commit that records the restore hold.
    pub(crate) async fn mcp_records_after_restore(&self) -> Result<Vec<Document>> {
        let mut puts = Vec::new();
        // Other partitions only follow partition zero's records.
        if self.my_partition().is_some_and(|partition| partition != 0) {
            return Ok(puts);
        }
        for mut stored in self.mcp_records::<StoredConnection>(CONNECTIONS_TESSELLATION).await? {
            if stored.connection.enabled {
                stored.connection.enabled = false;
                stored.connection.revision += 1;
                puts.push(document(CONNECTIONS_TESSELLATION, connection_id(&stored.connection.id), &stored)?);
            }
        }
        for mut grant in self.mcp_grants_where(|g| g.state == GrantState::Connected).await? {
            grant.state = GrantState::ReconnectNeeded;
            puts.push(document(GRANTS_TESSELLATION, grant.doc_id(), &grant)?);
        }
        Ok(puts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Credential, RoleDefinitions};
    use crate::network::discovery::{ROLE_ORACLE, ROLE_OVERSEER, ROLE_REPLICANT};
    use crate::users::RoleGrant;

    fn user(id: &str, role: &str) -> Principal {
        let roles = vec![RoleGrant { name: role.into(), tessellations: vec![] }];
        Principal::new(id.into(), id.into(), String::new(), roles, Credential::ApiKey { key_id: String::new() }, &RoleDefinitions::builtin())
    }

    fn bearer(token: &str, shared: bool) -> NewMcpCredential {
        NewMcpCredential { kind: AuthKind::Bearer, shared, token: Some(token.into()), client_id: None, client_secret: None }
    }

    /// An engine with an enabled custom connection, and a credential for it.
    async fn setup(id: &str) -> (HexDBEngine, std::path::PathBuf, Principal) {
        let (engine, dir) = crate::engine::test_engine().await;
        let admin = user("admin", "admin");
        connect(&engine, id, "https://one.example/mcp", &admin).await;
        engine.put_mcp_credential(id, bearer("the-token", true), &admin).await.unwrap();
        (engine, dir, admin)
    }

    async fn connect(engine: &HexDBEngine, id: &str, endpoint: &str, admin: &Principal) {
        let new = NewMcpConnection { id: id.into(), provider: CUSTOM.into(), label: id.into(), endpoint: Some(endpoint.into()), auth: AuthKind::Bearer, roles: vec!["reader".into()] };
        engine.create_mcp_connection(new, admin).await.unwrap();
        engine.update_mcp_connection(id, McpConnectionChange { revision: 1, label: None, endpoint: None, roles: None, enabled: Some(true) }, admin).await.unwrap();
    }

    async fn stored(engine: &HexDBEngine, id: &str) -> (StoredConnection, StoredGrant) {
        (engine.stored_mcp_connection(id).await.unwrap().unwrap(), engine.stored_mcp_grant(id, SHARED).await.unwrap().unwrap())
    }

    #[tokio::test]
    async fn a_sealed_credential_opens_only_where_it_was_stored() {
        let (engine, dir, admin) = setup("one").await;
        let (connection, grant) = stored(&engine, "one").await;
        assert!(!serde_json::to_string(&grant).unwrap().contains("the-token"));
        assert_eq!(engine.open_mcp_grant(&connection, &grant).unwrap().ok().unwrap().token.as_deref(), Some("the-token"));

        // Under another user, address or connection it doesn't open.
        let mut other = grant.clone();
        other.user_id = "someone".into();
        assert!(engine.open_mcp_grant(&connection, &other).unwrap().is_err());
        let mut moved = connection.clone();
        moved.connection.endpoint = "https://two.example/mcp".into();
        assert!(engine.open_mcp_grant(&moved, &grant).unwrap().is_err());
        // Nor under a connection made again with the same ID and address.
        engine.delete_mcp_connection("one", &admin).await.unwrap();
        assert!(engine.stored_mcp_grant("one", SHARED).await.unwrap().is_none());
        connect(&engine, "one", "https://one.example/mcp", &admin).await;
        let again = engine.stored_mcp_connection("one").await.unwrap().unwrap();
        assert!(engine.open_mcp_grant(&again, &grant).unwrap().is_err());
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The Oracle holds the record and the key: this rule, not cryptography, is what stops it.
    #[tokio::test]
    async fn only_the_overseer_opens_a_credential() {
        let (engine, dir, admin) = setup("one").await;
        let (connection, grant) = stored(&engine, "one").await;
        for role in [ROLE_ORACLE, ROLE_REPLICANT] {
            engine.set_role(role);
            assert!(engine.open_mcp_grant(&connection, &grant).is_err(), "{role}");
            assert!(engine.mcp_target(&connection, &admin, &Limits::default()).await.is_err(), "{role}");
        }
        engine.set_role(ROLE_OVERSEER);
        assert!(engine.open_mcp_grant(&connection, &grant).unwrap().is_ok());
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_users_own_credential_comes_before_the_shared_one() {
        let (engine, dir, _) = setup("one").await;
        let (connection, _) = stored(&engine, "one").await;
        engine.put_mcp_credential("one", bearer("their-own", false), &user("rita", "reader")).await.unwrap();
        for (who, token) in [("rita", "their-own"), ("ray", "the-token")] {
            let (target, _) = engine.mcp_target(&connection, &user(who, "reader"), &Limits::default()).await.unwrap().ok().unwrap();
            assert_eq!(target.credential.unwrap().expose(), token);
        }
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_restored_copy_needs_every_credential_entered_again() {
        let (engine, dir, admin) = setup("one").await;
        let backup = engine.backup(Some("mcp"), crate::engine::BackupScope::Lattice).await.unwrap();
        engine.shutdown().await.unwrap();
        drop(engine);
        let mut config = crate::HexConfig::default();
        config.storage.path = backup.path.clone();
        config.storage.encryption_key = "base64:BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into();
        let keys = Arc::new(crate::crypt::KeyRing::new(&[7u8; 32], &[]));
        let identity = crate::engine::HexIdentity { id: Ulid::generate(), name: "Test".into(), hex_type: ROLE_OVERSEER.into() };
        let restored = HexDBEngine::open(config, identity, keys).await.unwrap();

        // Before the hold is in the data, and after: the credential isn't opened.
        let (connection, grant) = stored(&restored, "one").await;
        assert!(restored.open_mcp_grant(&connection, &grant).is_err());
        restored.apply_restore_hold().await.unwrap();
        let (connection, grant) = stored(&restored, "one").await;
        assert_eq!((connection.connection.enabled, grant.state), (false, GrantState::ReconnectNeeded));
        assert_eq!(restored.open_mcp_grant(&connection, &grant).unwrap().err(), Some(Failure::Reauthorize));
        // Turning the connection on again isn't enough.
        let on = McpConnectionChange { revision: connection.connection.revision, label: None, endpoint: None, roles: None, enabled: Some(true) };
        restored.update_mcp_connection("one", on, &admin).await.unwrap();
        assert_eq!(restored.open_mcp_grant(&connection, &grant).unwrap().err(), Some(Failure::Reauthorize));
        restored.put_mcp_credential("one", bearer("entered-again", true), &admin).await.unwrap();
        let (connection, grant) = stored(&restored, "one").await;
        assert!(restored.open_mcp_grant(&connection, &grant).unwrap().is_ok());
        // Nothing turns them off a second time.
        restored.apply_restore_hold().await.unwrap();
        assert_eq!(stored(&restored, "one").await.1.state, GrantState::Connected);
        restored.shutdown().await.unwrap();
        drop(restored);
        std::fs::remove_dir_all(dir).unwrap();
        let _ = std::fs::remove_dir_all(&backup.path);
    }
}
