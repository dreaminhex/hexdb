// HexDB Core Integrations: what an operator checks before and after setup
//
// Three read-mostly operations behind Admin > Integrations and the management API:
//
//   test a connection     one real call to the provider: a short test message to the
//                         Slack channel, or one contact read from HubSpot. Allowed on a
//                         paused connection (to check a new credential before resuming)
//                         and audited.
//   preview a rule        the exact Slack message a document would produce now, decided
//                         as the connection user. The caller must be able to read the
//                         document and every field the rule sends.
//   effective grants      what the connection user may do in each tessellation the
//                         connection touches, without credentials.

use super::hubspot::HubSpot;
use super::slack;
use super::{AdapterInput, AdapterOutcome, CapturedFields, Decision, IntegrationConnection};
use crate::auth::{Action, Permission, Principal};
use crate::engine::{EngineError, HexDBEngine, TxOpKind, TxOperation};
use crate::users;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use ulid::Ulid;

impl HexDBEngine {
    /// Call the provider once with the connection's credential and say how it went.
    pub async fn test_integration_connection(&self, id: &str, actor: &Principal) -> Result<Value> {
        actor.require_action(Action::Integrations)?;
        let stored = self.stored_connection(id).await?.ok_or_else(|| EngineError::NotFound("Integration connection not found.".into()))?;
        let connection = stored.connection.clone();
        let credential = self.open_integration_credential(stored)?;
        let (ok, code, recovery) = match connection.provider.as_str() {
            "slack" => {
                let input = AdapterInput {
                    event_id: format!("test-{}", Ulid::generate()),
                    connection_id: connection.id.clone(),
                    connection_revision: connection.revision,
                    rule_id: String::new(),
                    rule_revision: 0,
                    operation: "connection.test".into(),
                    title: "HexDB connection test".into(),
                    link: None,
                    fields: json!({ "connection": connection.name }),
                    destination_ref: String::new(),
                };
                let adapter = slack::SlackAdapter::new(&self.config.integrations);
                match super::DeliveryAdapter::deliver(&adapter, &input, &credential).await {
                    AdapterOutcome::Delivered { .. } => (true, None, None),
                    AdapterOutcome::Retry { error_code, .. } | AdapterOutcome::DeadLetter { error_code } => {
                        let hint = slack::recovery(&error_code);
                        (false, Some(error_code), hint)
                    }
                    AdapterOutcome::OutcomeUnknown { error_code } => (false, Some(error_code), Some("Slack didn't confirm the test message; look in the channel.")),
                }
            }
            "hubspot" => {
                let result = match HubSpot::new(&self.config.integrations, &credential) {
                    Ok(client) => client.list(&[], false, None, 1).await.map(|_| ()),
                    Err(failure) => Err(failure),
                };
                match result {
                    Ok(()) => (true, None, None),
                    Err(failure) => {
                        let code = failure.code();
                        let hint = super::hubspot::Failure::recovery(&code);
                        (false, Some(code), hint)
                    }
                }
            }
            _ => bail!(super::invalid("Unknown provider.")),
        };
        self.audit(&actor.login, "integration.connection.test", id, json!({ "provider": connection.provider, "ok": ok, "code": code })).await;
        Ok(json!({ "ok": ok, "code": code, "recovery": recovery }))
    }

    /// The Slack message `document_id` would produce under this rule now, or why none.
    pub async fn preview_integration_rule(&self, rule_id: &str, document_id: &str, actor: &Principal) -> Result<Value> {
        actor.require_action(Action::Integrations)?;
        let rule = self.get_notification_rule(rule_id).await?.ok_or_else(|| EngineError::NotFound("Integration rule not found.".into()))?;
        let id = Ulid::from_string(document_id).map_err(|_| super::invalid("Give a document ID."))?;
        // Read as the caller: their permissions and row filters decide whether they may see it.
        let get = |tessellation: &str| vec![TxOperation { kind: TxOpKind::Get, tessellation: tessellation.into(), id: Some(id), data: None, ttl: None, if_version: None, if_match: None, filter: None, filter_source: None }];
        let mut found = None;
        for tessellation in &rule.tessellations {
            if actor.require(Permission::Read, tessellation).is_err() || !self.tessellation_exists(tessellation) {
                continue;
            }
            if Box::pin(crate::access::as_caller(Arc::new(actor.clone()), self.transaction(&get(tessellation), None))).await.is_ok() {
                found = Some(tessellation.clone());
                break;
            }
        }
        let tessellation = found.ok_or_else(|| EngineError::NotFound("No document with that ID that you can read is in the rule's tessellations.".into()))?;
        // The document as stored (from whichever partition holds it), for the rule to decide on.
        let outcome = Box::pin(self.transaction(&get(&tessellation), None)).await?;
        let mut data = outcome.value.results.into_iter().next().and_then(|r| r.document).unwrap_or(Value::Null);
        if let Some(map) = data.as_object_mut() {
            map.remove("id");
            map.remove("_ttl");
        }
        let doc = crate::document::Document { id, tessellation: tessellation.clone(), data: crate::document::infer_fields_from_json(&data), ttl: None };
        crate::sealed::wipe(data);
        // The caller must see every field the rule would send, as it is, or the preview
        // would show them more than they may read.
        if actor.scope(&tessellation, Action::Read).for_document(&doc).check_fields(rule.fields.iter().map(String::as_str)).is_err() {
            bail!(EngineError::Forbidden("This rule sends a field you can't read, so it can't be previewed for you.".into()));
        }
        let decision = Box::pin(self.authorize_rule(&rule, "preview", &doc, &CapturedFields::All)).await?;
        Ok(match decision {
            Decision::Send(input) => json!({ "decision": "send", "message": slack::message(&input) }),
            Decision::NoMatch => json!({ "decision": "no_match", "reason": "The document doesn't match the rule's filter, or the connection user can't read it." }),
            Decision::Wait => json!({ "decision": "paused", "reason": "The rule or its connection is paused." }),
            Decision::Refused(code) => json!({ "decision": "refused", "code": code }),
        })
    }

    /// What the connection user may do where the connection reads or writes.
    pub async fn integration_connection_grants(&self, id: &str, actor: &Principal) -> Result<Value> {
        actor.require_action(Action::Integrations)?;
        let connection: IntegrationConnection = self.get_integration_connection(id).await?.ok_or_else(|| EngineError::NotFound("Integration connection not found.".into()))?;
        let mut tessellations: BTreeSet<String> = connection.destination_tessellations.iter().cloned().collect();
        for rule in self.list_notification_rules().await?.into_iter().filter(|r| r.connection_id == connection.id) {
            tessellations.extend(rule.tessellations);
        }
        let principal = match users::principal_for(self, &connection.principal_user_id, "integration").await {
            Ok(principal) => principal,
            Err(_) => return Ok(json!({ "principal": null, "available": false, "tessellations": [] })),
        };
        let rows: Vec<Value> = tessellations
            .iter()
            .map(|tessellation| {
                let read = principal.require(Permission::Read, tessellation).is_ok();
                let write = principal.require(Permission::Write, tessellation).is_ok();
                let scope = principal.scope(tessellation, Action::Read);
                json!({
                    "tessellation": tessellation,
                    "read": read,
                    "write": write,
                    "row_filter": scope.filter.is_some(),
                    "protected_fields": scope.protects_fields(),
                    "import_destination": connection.destination_tessellations.contains(tessellation),
                })
            })
            .collect();
        Ok(json!({
            "principal": { "id": connection.principal_user_id, "login": principal.login },
            "available": !principal.is_admin(),
            "allowed_destinations": connection.allowed_destinations,
            "tessellations": rows,
        }))
    }
}
