// HexDB Core MCP client: reading from a provider
//
// `read_mcp` runs one approved operation for one user: the switches, the user's roles,
// the approval, the arguments and the limits are checked before anything is sent, the
// tool is checked to be the one that was approved, it's called once, and only the
// operation's fields come back. It runs on partition zero's Overseer and holds no lock
// while it waits on the provider. The audit trail records who read through which
// connection and how it went, never the arguments or the answer.

use super::atlassian;
use super::operations::{self, Link, Operation, Projected};
use super::store::{document, invalid, recovery, AuthKind, GrantState, StoredConnection, ENABLED, SHARED};
use super::{Connection, Failure, Limits, Listing};
use crate::ai::AiTool;
use crate::auth::{Action, Principal};
use crate::engine::{EngineError, HexDBEngine};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

pub const USAGE_TESSELLATION: &str = "_integrations_mcp_usage";
/// Most calls through one connection in a minute.
const PER_MINUTE: usize = 30;

/// When each connection's recent calls were (in memory: a failover starts it again).
pub type RecentCalls = HashMap<String, VecDeque<Instant>>;

/// A connection's calls today, stored so a failover or restart doesn't start the day again.
#[derive(Default, Serialize, Deserialize)]
struct Usage {
    connection_id: String,
    day: String,
    calls: u32,
}

/// A read to make.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpRead {
    pub operation: String,
    #[serde(default)]
    pub input: Value,
    /// The user's own words, which free-text arguments must come from.
    #[serde(default)]
    pub question: String,
}

/// What a read found, or why it didn't: `code` is set exactly when `content` isn't.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpEvidence {
    pub provider: String,
    pub operation: String,
    pub resource: Option<String>,
    pub links: Vec<Link>,
    pub retrieved_at: Option<i64>,
    pub content: Option<Value>,
    pub code: Option<String>,
    pub message: Option<String>,
}

impl McpEvidence {
    /// A read that wasn't made, or failed.
    pub fn failed(provider: &str, operation: &str, code: &str, message: impl Into<String>) -> McpEvidence {
        McpEvidence {
            provider: provider.into(),
            operation: operation.into(),
            resource: None,
            links: Vec::new(),
            retrieved_at: None,
            content: None,
            code: Some(code.into()),
            message: Some(message.into()),
        }
    }
}

/// A connection someone may choose for a question.
#[derive(Debug, Clone, Serialize)]
pub struct McpChoice {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub provider_name: String,
    /// Only approved, usable operations. Do not expose endpoints, credentials or custom policy values.
    pub operations: Vec<String>,
    pub resources: Vec<String>,
    /// Approved item links. Access summaries require no external lookups.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, String>,
    /// Whether the user needs a delegated sign-in depends on the connection, even for one provider.
    pub auth: AuthKind,
    /// `ready`, `credential_needed` or `reconnect_needed`.
    pub state: &'static str,
}

/// A chosen connection, and what a model may do with it.
pub struct McpToolset {
    pub choice: McpChoice,
    /// Each tool, and the operation it runs.
    pub tools: Vec<(AiTool, String)>,
}

impl HexDBEngine {
    pub(super) fn mcp_enabled(&self) -> bool {
        self.config_value(ENABLED) == json!(true)
    }

    /// Whether this hex is the one that calls providers.
    pub fn makes_mcp_calls(&self) -> bool {
        self.is_writable() && (self.partition_map().is_single() || self.my_partition() == Some(0))
    }

    /// Whether this user may read through connections from a question. Visitors of a public
    /// demo share a login, so they may not, whatever their roles.
    pub fn may_use_mcp_in_tess(&self, actor: &Principal) -> bool {
        self.mcp_enabled() && actor.has(Action::Chat) && (actor.is_admin() || !self.config.security.demo_mode)
    }

    /// The operations a connection may run: approved, and usable with its resources.
    fn mcp_operations_of<'a>(&self, stored: &'a StoredConnection) -> impl Iterator<Item = Operation<'a>> + use<'a> {
        let connection = &stored.connection;
        connection
            .operations
            .iter()
            .filter_map(move |a| a.resolve(&connection.provider))
            .filter(move |o| o.usable(&connection.resources))
    }

    async fn mcp_choice(&self, stored: &StoredConnection, actor: &Principal) -> Result<McpChoice> {
        let connection = &stored.connection;
        let state = if connection.auth == AuthKind::None {
            "ready"
        } else {
            let grant = match self.stored_mcp_grant(&connection.id, &actor.user_id).await? {
                Some(own) => Some(own),
                None if connection.auth == AuthKind::Oauth => None,
                None => self.stored_mcp_grant(&connection.id, SHARED).await?,
            };
            match grant.map(|g| g.state) {
                Some(GrantState::Connected) => "ready",
                Some(GrantState::ReconnectNeeded) => "reconnect_needed",
                None => "credential_needed",
            }
        };
        let provider_name = super::store::provider_name(&connection.provider).to_string();
        let mut resources: Vec<String> = self
            .mcp_operations_of(stored)
            .filter(|op| op.provider == "atlassian")
            .flat_map(|op| {
                let key = atlassian::parameter(op.tool);
                atlassian::ids(op.tool, &connection.resources).into_iter().map(move |id| format!("{key}:{id}"))
            })
            .collect();
        if !matches!(connection.provider.as_str(), "atlassian" | "custom" | "microsoft-learn") && self.mcp_operations_of(stored).next().is_some() {
            resources.clone_from(&connection.resources);
        }
        let links = resources
            .iter()
            .filter_map(|item| {
                let (site, _) = atlassian::scope(&connection.resources)?;
                Some((item.clone(), atlassian::item_url(site, item)?))
            })
            .collect();
        Ok(McpChoice {
            id: connection.id.clone(),
            label: connection.label.clone(),
            provider: connection.provider.clone(),
            provider_name,
            operations: self.mcp_operations_of(stored).map(|op| op.id.to_owned()).collect(),
            resources,
            links,
            auth: connection.auth,
            state,
        })
    }

    /// The connections this user may choose for a question. Any hex can say.
    pub async fn mcp_choices(&self, actor: &Principal) -> Result<Vec<McpChoice>> {
        let mut choices = Vec::new();
        if self.may_use_mcp_in_tess(actor) {
            for stored in self.stored_mcp_connections().await? {
                if stored.connection.enabled && stored.allows(actor) && self.mcp_operations_of(&stored).next().is_some() {
                    choices.push(self.mcp_choice(&stored, actor).await?);
                }
            }
        }
        choices.sort_by(|a, b| a.label.cmp(&b.label));
        Ok(choices)
    }

    /// What a model may do with the connection a user chose.
    pub async fn mcp_toolset(&self, id: &str, actor: &Principal) -> Result<McpToolset> {
        let stored = self.mcp_connection_for(id, actor).await?;
        if !self.may_use_mcp_in_tess(actor) || !stored.connection.enabled {
            bail!(EngineError::Forbidden("That connection isn't available for questions.".into()));
        }
        let resources = &stored.connection.resources;
        let tools = self
            .mcp_operations_of(&stored)
            .map(|o| {
                (
                    AiTool {
                        name: o.tool_name(),
                        description: o.description().into(),
                        input_schema: o.input_schema(resources),
                    },
                    o.id.to_owned(),
                )
            })
            .collect();
        Ok(McpToolset {
            choice: self.mcp_choice(&stored, actor).await?,
            tools,
        })
    }

    /// Count a call against the connection's limits, or say why it can't be made.
    async fn admit_mcp_call(&self, id: &str, per_day: u32) -> Result<std::result::Result<(), &'static str>> {
        let mut recent = self.mcp_recent.lock().await;
        let times = recent.entry(id.to_string()).or_default();
        while times.front().is_some_and(|t| t.elapsed() >= Duration::from_secs(60)) {
            times.pop_front();
        }
        if times.len() >= PER_MINUTE {
            return Ok(Err("This connection has made its calls for this minute. Try again shortly."));
        }
        let doc_id = super::store::usage_id(id);
        let mut usage: Usage = self
            .get_system_document(USAGE_TESSELLATION, doc_id)
            .await?
            .and_then(|doc| serde_json::from_value(doc.data_json()).ok())
            .unwrap_or_default();
        let today = crate::clock::format(jiff::Timestamp::now(), "%Y-%m-%d");
        if usage.day != today {
            usage = Usage {
                connection_id: id.into(),
                day: today,
                calls: 0,
            };
        }
        if usage.calls >= per_day {
            return Ok(Err("This connection has made its calls for today. The count starts again at midnight UTC."));
        }
        usage.calls += 1;
        self.commit_system(vec![document(USAGE_TESSELLATION, doc_id, &usage)?], Vec::new()).await?;
        times.push_back(Instant::now());
        Ok(Ok(()))
    }

    /// Run one approved operation as this user, for the audit trail as `action`. An error is
    /// about the caller or the connection; how the read went is in the evidence.
    pub async fn read_mcp(&self, id: &str, read: &McpRead, actor: &Principal, action: &str) -> Result<McpEvidence> {
        if !self.mcp_enabled() {
            bail!(EngineError::Forbidden(format!(
                "External MCP connections are off. An administrator can turn them on ({ENABLED})."
            )));
        }
        self.may_open_credentials()?;
        let mut term = self.mcp_outbound.subscribe();
        let stored = self.mcp_connection_for(id, actor).await?;
        let connection = &stored.connection;
        if !connection.enabled {
            bail!(EngineError::Conflict("This connection is disabled.".into()));
        }
        let approval = connection.operations.iter().find(|a| a.id == read.operation);
        let failed = |code: &str, message: &str| McpEvidence::failed(&connection.provider, approval.map_or("unknown", |a| &a.id), code, message);
        let started = Instant::now();
        let mut credential_version = None;
        let mut stamp = None;
        let evidence = 'read: {
            // Only authenticated admin chat uses private Atlassian grants on the
            // Playground. Direct demo reads still require the exact public tuple.
            let admin_chat = action == "ai.chat.mcp_read" && actor.is_admin() && connection.provider == "atlassian";
            if self.config.security.demo_mode && !admin_chat && !demo_read(&connection.provider, &connection.resources, read) {
                break 'read failed("mcp_argument_refused", "The public demonstration allows only its predefined reads.");
            }
            let (Some(operation), Some(approval)) = (approval.and_then(|a| a.resolve(&connection.provider)), approval) else {
                break 'read failed(
                    "mcp_operation_not_approved",
                    "An administrator hasn't approved that operation for this connection.",
                );
            };
            let prepared = match operation.prepare(&read.input, &read.question, &connection.resources) {
                Ok(prepared) => prepared,
                Err(message) => break 'read failed("mcp_argument_refused", &message),
            };
            let resource = prepared.resource.clone();
            if action == "ai.chat.mcp_read"
                && matches!(operation.id, "jira.issue" | "confluence.page")
                && !read
                    .question
                    .split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_'))
                    .any(|token| resource.as_ref().is_some_and(|id| id.eq_ignore_ascii_case(token)))
            {
                break 'read failed(
                    "mcp_argument_refused",
                    "Use the exact issue key or page ID in the question, or an approved board or space.",
                );
            }
            let _slot = match self.mcp_outbound.enter(&connection.provider) {
                Ok(slot) => slot,
                Err(failure) => break 'read failed(failure.code(), recovery(&failure)),
            };
            if let Err(message) = self.admit_mcp_call(id, connection.calls_per_day).await? {
                break 'read McpEvidence {
                    resource: resource.clone(),
                    ..failed("mcp_limit_reached", message)
                };
            }
            let limits = Limits::default();
            let budget = limits.total;
            // One deadline for the sign-in and the call.
            let work = async {
                let (target, version) = match self.mcp_target(&stored, actor, &limits).await? {
                    Ok(found) => found,
                    Err(failure) => return Ok(Err(failure.into())),
                };
                credential_version = version.map(|(v, _)| v);
                stamp = version.map(|(_, s)| s);
                // Re-check after discovery and before sending any business arguments.
                let authorized = || async {
                    self.may_open_credentials().map_err(|_| Failure::Denied)?;
                    let current = self.stored_mcp_connection(id).await.map_err(|_| Failure::Denied)?.ok_or(Failure::Denied)?;
                    if !self.mcp_enabled() || current.namespace != stored.namespace || current.connection.revision != connection.revision {
                        return Err(Failure::Denied);
                    }
                    let fresh = crate::users::principal_for(self, &actor.user_id, "mcp").await.map_err(|_| Failure::Denied)?;
                    if !current.allows(&fresh) || (action == "ai.chat.mcp_read" && !self.may_use_mcp_in_tess(&fresh)) {
                        return Err(Failure::Denied);
                    }
                    if stamp != self.mcp_grant_stamp(id, &actor.user_id).await.map_err(|_| Failure::Denied)? {
                        return Err(Failure::Reauthorize);
                    }
                    Ok(())
                };
                let run = async {
                    authorized().await?;
                    let mut session = Connection::open_for(&target, limits, connection.auth).await?;
                    let outcome = async {
                        let listing = session.tools().await?;
                        let tool = operation.find(&listing.tools).ok_or(Refusal::Changed)?;
                        if operation.print(tool, &listing.tools) != approval.fingerprint || !operation.fits(tool) {
                            return Err(Refusal::Changed);
                        }
                        let mut resources = connection.resources.clone();
                        let mut request = prepared;
                        if operation.id == "confluence.space" {
                            let key = request.resource.as_deref().ok_or(Failure::Denied)?;
                            if !key.bytes().all(|b| b.is_ascii_digit()) {
                                let (_, cloud) = atlassian::scope(&resources).ok_or(Failure::Denied)?;
                                let lookup = atlassian::select(atlassian::RESOLVE, &listing.tools).ok_or(Refusal::Changed)?;
                                let args = atlassian::wire_arguments(atlassian::RESOLVE, lookup, cloud, key).ok_or(Refusal::Changed)?;
                                check_wire(&args)?;
                                authorized().await?;
                                let reply = session.call(&lookup.name, args).await?;
                                authorized().await?;
                                let value = parse_reply(&reply).ok_or(Failure::InvalidResponse)?;
                                let id = atlassian::resolve_key(key, &resources, &value).ok_or(Failure::InvalidResponse)?;
                                resources.push(format!("space:{id}"));
                                request.resource = Some(id);
                            }
                        }
                        let arguments = operation.arguments(tool, &request, &resources).ok_or(Refusal::Changed)?;
                        // Re-check the final wire arguments after provider-specific mapping.
                        check_wire(&arguments)?;
                        authorized().await?;
                        let reply = session.call(&tool.name, arguments).await?;
                        authorized().await?;
                        let mut projected = operation.project(&reply, &request, &resources).ok_or(Failure::InvalidResponse)?;
                        if operation.id == "confluence.space" {
                            // Page text needs its own approval. Only a unique match in this
                            // space can trigger a read, and its space is checked again on return.
                            if let (Some(page), Some(id)) = (
                                connection.operations.iter().find(|a| a.id == "confluence.page"),
                                atlassian::named_page(&projected.content, &read.question),
                            ) {
                                let op = page.resolve("atlassian").ok_or(Failure::Denied)?;
                                let reader = op.find(&listing.tools).ok_or(Refusal::Changed)?;
                                if op.print(reader, &listing.tools) != page.fingerprint || !op.fits(reader) {
                                    return Err(Refusal::Changed);
                                }
                                resources.retain(|s| !s.starts_with("confluence:"));
                                resources.push(format!("confluence:{}/{id}", request.resource.as_deref().ok_or(Failure::Denied)?));
                                let page = op.prepare(&json!({"page":id}), "", &resources).map_err(|_| Failure::Denied)?;
                                let args = op.arguments(reader, &page, &resources).ok_or(Refusal::Changed)?;
                                check_wire(&args)?;
                                authorized().await?;
                                let detail = session.call(&reader.name, args).await?;
                                authorized().await?;
                                projected.content["page"] = op.project(&detail, &page, &resources).ok_or(Failure::InvalidResponse)?.content;
                            }
                        }
                        if action == "ai.chat.mcp_read" && connection.provider == "atlassian" {
                            let (site, _) = atlassian::scope(&resources).ok_or(Failure::Denied)?;
                            let page = if operation.id == "confluence.space" {
                                &projected.content["page"]
                            } else {
                                &projected.content
                            };
                            if operation.id == "jira.board" || (operation.id == "confluence.space" && page.is_null()) {
                                let (field, id, kind) = if operation.id == "jira.board" {
                                    ("open_issues", "key", "issue")
                                } else {
                                    ("pages", "id", "page")
                                };
                                for row in projected.content[field].as_array().into_iter().flatten() {
                                    let Some(title) = row[id].as_str() else { continue };
                                    if let Some(url) = atlassian::item_url(site, &format!("{kind}:{title}")) {
                                        projected.links.push(Link { title: title.into(), url });
                                    }
                                }
                            }
                            let item = match operation.id {
                                "confluence.page" | "confluence.space" => page["id"].as_str().map(|id| format!("page:{id}")),
                                "jira.issue" => resource.as_ref().map(|id| format!("issue:{id}")),
                                _ => None,
                            };
                            if let Some(url) = item.and_then(|id| atlassian::item_url(site, &id)) {
                                let title = page["title"].as_str().or(resource.as_deref()).unwrap_or("Atlassian");
                                projected.links.push(Link { title: title.to_string(), url });
                            }
                        }
                        if projected.content.to_string().len() > 32 * 1024 {
                            return Err(Failure::TooLarge.into());
                        }
                        Ok(projected)
                    }
                    .await;
                    session.close().await;
                    outcome
                };
                anyhow::Ok(run.await)
            };
            let outcome = tokio::select! {
                biased;
                _ = term.changed() => Err(Refusal::Failed(Failure::Denied)),
                result = tokio::time::timeout(budget, work) => result.unwrap_or(Ok(Err(Refusal::Failed(Failure::Timeout))))?,
            };
            match outcome {
                Ok(Projected { content, links }) => McpEvidence {
                    provider: connection.provider.clone(),
                    operation: operation.id.into(),
                    resource: resource.clone(),
                    links,
                    retrieved_at: Some(jiff::Timestamp::now().as_millisecond()),
                    content: Some(content),
                    code: None,
                    message: None,
                },
                Err(refusal) => {
                    let evidence = match &refusal {
                        Refusal::Changed => failed(
                            "mcp_tool_changed",
                            "The provider changed this tool since it was approved. An administrator has to review it.",
                        ),
                        Refusal::Failed(failure) => {
                            self.mcp_outbound.record(&connection.provider, failure);
                            if *failure == Failure::Reauthorize {
                                self.mcp_rejected_token(id, &actor.user_id, stamp).await?;
                            }
                            failed(failure.code(), recovery(failure))
                        }
                    };
                    McpEvidence {
                        resource: resource.clone(),
                        ..evidence
                    }
                }
            }
        };
        let bytes = evidence.content.as_ref().map(|c| c.to_string().len());
        let details = json!({
            "operation": approval.map(|a| &a.id),
            "tenant":self.config.network.lattice_name, "provider":connection.provider, "correlation_id":ulid::Ulid::generate().to_string(),
            "ok": evidence.code.is_none(), "code": evidence.code,
            "credential_version": credential_version, "bytes": bytes, "elapsed_ms": started.elapsed().as_millis() as u64,
        });
        self.audit(&actor.login, action, id, details).await;
        Ok(evidence)
    }

    /// Look at a connection's tools for an administrator to approve: each operation HexDB
    /// has for the provider, and whether the server's tool is there, fits and is unchanged.
    pub async fn discover_mcp(&self, id: &str, actor: &Principal) -> Result<Value> {
        actor.require_admin()?;
        let (stored, outcome, _) = self.probe_mcp(id, actor).await?;
        let connection = &stored.connection;
        let (_, listing) = match outcome {
            Ok(found) => found,
            Err(failure) => {
                self.audit(&actor.login, "integration.mcp.discover", id, json!({ "ok": false, "code": failure.code() }))
                    .await;
                return Ok(json!({ "ok": false, "code": failure.code(), "recovery": recovery(&failure), "operations": [] }));
            }
        };
        if connection.provider == super::store::CUSTOM {
            let operations = super::custom::discover(&listing.tools, &connection.operations);
            let others = listing.tools.iter().filter(|t| !operations.iter().any(|o| o["tool"] == t.name)).count();
            self.audit(
                &actor.login,
                "integration.mcp.discover",
                id,
                json!({ "ok": true, "tools": listing.tools.len() }),
            )
            .await;
            return Ok(json!({ "ok": true, "code":null, "recovery":null, "operations":operations, "other_tools":others, "complete":listing.complete }));
        }
        let known: Vec<&Operation> = operations::for_provider(&connection.provider).collect();
        let found: Vec<Value> = known
            .iter()
            .map(|operation| {
                let tool = operation.find(&listing.tools);
                let print = tool.map(|t| operation.print(t, &listing.tools));
                let approved = connection.operations.iter().find(|a| a.id == operation.id);
                let state = match (tool, approved) {
                    (None, _) => "missing",
                    (Some(tool), _) if !operation.fits(tool) => "incompatible",
                    (Some(_), None) => "new",
                    (Some(_), Some(a)) if Some(&a.fingerprint) == print.as_ref() => "approved",
                    _ => "changed",
                };
                json!({
                    "id": operation.id, "title": operation.title, "tool": tool.map_or(operation.tool, |t| t.name.as_str()), "state": state, "fingerprint": print,
                    "says_read_only": tool.map(|t| t.says_read_only),
                })
            })
            .collect();
        let others = listing
            .tools
            .iter()
            .filter(|t| !known.iter().any(|o| o.find(&listing.tools).is_some_and(|tool| tool.name == t.name)))
            .count();
        self.audit(
            &actor.login,
            "integration.mcp.discover",
            id,
            json!({ "ok": true, "tools": listing.tools.len() }),
        )
        .await;
        Ok(json!({ "ok": true, "code": null, "recovery": null, "operations": found, "other_tools": others, "complete": listing.complete }))
    }

    /// Sign in to a connection's server and list its tools: the revision spoken and the
    /// tools, or why not, and the version of the credential used.
    #[allow(clippy::type_complexity)]
    pub(super) async fn probe_mcp(
        &self,
        id: &str,
        actor: &Principal,
    ) -> Result<(StoredConnection, std::result::Result<(String, Listing), Failure>, Option<u64>)> {
        if !self.mcp_enabled() {
            bail!(EngineError::Forbidden(format!(
                "External MCP connections are off. An administrator can turn them on ({ENABLED})."
            )));
        }
        self.may_open_credentials()?;
        let Some(stored) = self.stored_mcp_connection(id).await? else {
            bail!(super::store::not_found())
        };
        let limits = Limits::default();
        let mut term = self.mcp_outbound.subscribe();
        let _slot = match self.mcp_outbound.enter(&stored.connection.provider) {
            Ok(slot) => slot,
            Err(failure) => return Ok((stored, Err(failure), None)),
        };
        let budget = limits.total;
        let mut credential = None;
        let mut stamp = None;
        let work = async {
            // Outside every lock: this waits on someone else's server.
            let (target, version) = match self.mcp_target(&stored, actor, &limits).await? {
                Ok(found) => found,
                Err(failure) => return Ok(Err(failure)),
            };
            credential = version.map(|(v, _)| v);
            stamp = version.map(|(_, s)| s);
            self.may_open_credentials()?;
            let outcome = async {
                let verify = || async {
                    self.may_open_credentials().map_err(|_| Failure::Denied)?;
                    let current = self.stored_mcp_connection(id).await.map_err(|_| Failure::Denied)?.ok_or(Failure::Denied)?;
                    if !self.mcp_enabled() || stored.namespace != current.namespace || stored.connection.revision != current.connection.revision {
                        return Err(Failure::Denied);
                    }
                    if self.mcp_grant_stamp(id, &actor.user_id).await.map_err(|_| Failure::Denied)? != stamp {
                        return Err(Failure::Reauthorize);
                    }
                    Ok(())
                };
                verify().await?;
                let mut connection = Connection::open_for(&target, limits, stored.connection.auth).await?;
                let protocol = connection.protocol_version();
                let listing = connection.tools().await;
                connection.close().await;
                verify().await?;
                Ok((protocol, listing?))
            }
            .await;
            anyhow::Ok(outcome)
        };
        let outcome = tokio::select! {
            biased;
            _ = term.changed() => Err(Failure::Denied),
            result = tokio::time::timeout(budget, work) => result.unwrap_or(Ok(Err(Failure::Timeout)))?,
        };
        if let Err(ref failure) = outcome {
            self.mcp_outbound.record(&stored.connection.provider, failure);
        }
        if outcome.as_ref().is_err_and(|f| *f == Failure::Reauthorize) {
            self.mcp_rejected_token(id, &actor.user_id, stamp).await?;
        }
        Ok((stored, outcome, credential))
    }
}

fn check_wire(args: &serde_json::Map<String, Value>) -> Result<(), Failure> {
    let serialized = serde_json::to_string(args).map_err(|_| Failure::Denied)?;
    operations::safe_arguments(&serialized).then_some(()).ok_or(Failure::Denied)
}

fn parse_reply(reply: &super::Reply) -> Option<Value> {
    reply.structured.clone().or_else(|| serde_json::from_str(reply.text.first()?).ok())
}

/// The hosted site supplies these exact arguments server-side. Apply the same
/// boundary on the lattice even if a caller bypasses the public handler.
fn demo_read(provider: &str, resources: &[String], read: &McpRead) -> bool {
    match (provider, read.operation.as_str()) {
        ("github", "github.latest_release") => read.input == json!({"repository":operations::GITHUB_REPOSITORY}),
        ("microsoft-learn", "learn.search") => read.input == json!({"query":"Azure retry guidance"}),
        ("atlassian", "jira.issue") => super::atlassian::demo_scope(resources) && read.input == json!({"issue":super::atlassian::DEMO_ISSUE}),
        ("atlassian", "confluence.page") => super::atlassian::demo_scope(resources) && read.input == json!({"page":super::atlassian::DEMO_PAGE}),
        _ => false,
    }
}

/// Why a call gave nothing.
enum Refusal {
    Failed(Failure),
    /// The tool is gone, or isn't the one that was approved.
    Changed,
}

impl From<Failure> for Refusal {
    fn from(failure: Failure) -> Self {
        Refusal::Failed(failure)
    }
}

/// An approval to store: which operation, and the fingerprint the administrator saw.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub id: String,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<super::custom::Policy>,
}

impl Approval {
    fn resolve(&self, provider: &str) -> Option<Operation<'_>> {
        match (provider, self.policy.as_ref()) {
            (super::store::CUSTOM, Some(policy)) => Operation::custom(&self.id, policy),
            (_, None) => operations::operation(provider, &self.id).copied(),
            _ => None,
        }
    }
}

pub(super) fn check_approvals(provider: &str, approvals: &[Approval]) -> Result<()> {
    if approvals.len() > 20 {
        bail!(invalid("Approve at most 20 operations per connection."));
    }
    for (i, approval) in approvals.iter().enumerate() {
        let print_ok = approval.fingerprint.len() == 32 && approval.fingerprint.bytes().all(|c| c.is_ascii_hexdigit());
        if approval.resolve(provider).is_none() || !print_ok || approvals[..i].iter().any(|a| a.id == approval.id) {
            bail!(invalid(
                "Approve operations of this connection's provider, each once, with the fingerprint discovery gave."
            ));
        }
    }
    Ok(())
}

pub(super) fn check_resources(provider: &str, resources: &[String]) -> Result<()> {
    if resources.len() > 50 {
        bail!(invalid("Supply at most 50 resources."));
    }
    let repeated = resources
        .iter()
        .enumerate()
        .any(|(i, r)| resources[..i].iter().any(|other| other.eq_ignore_ascii_case(r)));
    if provider == "atlassian" && !resources.is_empty() && super::atlassian::scope(resources).is_none() {
        bail!(invalid(
            "Give one Atlassian site (site:example.atlassian.net), then a board (board:2), space (space:TEAM), issue (jira:OPS-12) or page (confluence:123)."
        ));
    }
    if !resources.is_empty() && super::presets::endpoint(provider, "", resources).is_none() {
        bail!(invalid("Limit this connection to a single project."));
    }
    if repeated || !resources.iter().all(|r| operations::valid_resource(provider, r)) {
        bail!(invalid("Supply up to 50 distinct resources within this provider’s read scope."));
    }
    Ok(())
}
