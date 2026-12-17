// HexDB Core Integrations: scheduled, one-way HubSpot contact imports
//
// An import job copies the approved properties of a HubSpot account's contacts into one
// tessellation, as the connection's integration user: its write permission, row filters
// and field masks apply to every write, through the normal transaction path (so a
// contact lands in whichever partition owns it).
//
// Identity. A contact's document ID is derived from the provider, the HubSpot account,
// the object type and the contact's ID, so a replayed page, a changed email or another
// worker writes the same document, and equal IDs in two accounts stay two documents.
// Each document carries an `import` field: where it came from (provider, account,
// object, ID), when HubSpot last changed it, a hash of the imported values, the run and
// origin that wrote it, and its state. The field is signed with the lattice keys, so a
// copy anyone else wrote can't pass as an import (see `ImportMeta::verify`).
//
// Versions. A contact is written only if it's newer than the document's signed
// `(modified, hash)`: an older one is stale, an equal one unchanged (a replay writes
// nothing). Equal timestamps with different values resolve the same way everywhere, by
// the hash. A document whose `import` isn't signed is overwritten with HubSpot's values.
//
// Runs. The first run is a backfill (every contact, origin "backfill"). Later runs read
// what changed since the watermark (origin "live"), going back `OVERLAP` to cover
// HubSpot's search index lag. Every `reconcile_hours` a run reads every contact again
// (origin "reconciliation") and then the archived ones. Only a live creation counts as a
// new document for notification rules: backfilled and reconciled documents don't (see
// `HexDBEngine::capture_integration_events`), and an update never does.
//
// Checkpoints. The run's phase, page cursor and watermark are saved, with the lattice,
// after each page's writes are durable, so a restart or another Overseer resumes from
// the last page; a page read twice converges. A contact that can't be written (outside
// the user's rows, a refused field) is recorded as rejected, with a code and no values,
// and the run moves on; the next reconciliation tries it again.
//
// Archives and merges. An archived contact keeps its document, marked
// `import.state = "archived"`. A contact merged into another is marked "merged" with
// `merged_into`. A contact that's simply absent from a scan is left as it was: HubSpot
// gives no evidence that it's gone, so the last known record stays.

use super::hubspot::{Contact, Failure, HubSpot, Page, MERGED, MODIFIED, PAGE, SEARCH_LIMIT};
use super::{doc_id, invalid, read_stored, ImportJob, IMPORT_FIELD};
use crate::auth::{Action, Principal};
use crate::engine::{TxOpKind, TxOperation};
use crate::engine::{EngineError, HexDBEngine};
use crate::users;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;
use ulid::Ulid;

pub const IMPORT_STATE_TESSELLATION: &str = "_integration_import_state";
pub const IMPORT_REJECTS_TESSELLATION: &str = "_integration_import_rejects";
/// How far back a live run reads, for changes HubSpot's search hadn't indexed yet.
const OVERLAP_MS: i64 = 5 * 60_000;
/// Pages one call of the worker reads before letting other jobs run.
const PAGES_PER_TURN: usize = 20;
/// Rejected records shown with a job's status.
const REJECTS_SHOWN: usize = 100;

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// The document ID of an imported record: the same for every replay, worker and
/// connection to the same account.
pub fn imported_id(provider: &str, account: &str, object: &str, source_id: &str) -> Ulid {
    super::hashed_id("HexDB 2026 imported record id v1", &format!("{provider}\0{account}\0{object}\0{source_id}"))
}

/// Where an imported document came from, signed by the lattice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportMeta {
    pub provider: String,
    pub account: String,
    pub object: String,
    pub id: String,
    /// When the provider last changed it, epoch ms.
    pub modified: i64,
    /// Hash of the imported values, the tie-breaker for equal `modified`.
    pub hash: String,
    /// backfill, live or reconciliation.
    pub origin: String,
    pub run: String,
    /// active, archived or merged.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_into: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
    #[serde(default)]
    pub sig: String,
}

impl ImportMeta {
    fn signed_bytes(&self, tessellation: &str, doc: Ulid) -> Vec<u8> {
        format!(
            "{tessellation}\0{doc}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
            self.provider, self.account, self.object, self.id, self.modified, self.hash, self.origin, self.run, self.state,
            self.merged_into.as_deref().unwrap_or_default(), self.archived_at.unwrap_or_default()
        )
        .into_bytes()
    }

    fn sign(mut self, engine: &HexDBEngine, tessellation: &str, doc: Ulid) -> Self {
        self.sig = engine.lattice_keys.sign_record(&self.signed_bytes(tessellation, doc));
        self
    }

    /// A document's `import` field, if HexDB wrote it for this document.
    pub fn verify(engine: &HexDBEngine, tessellation: &str, doc: Ulid, data: &Value) -> Option<ImportMeta> {
        let meta: ImportMeta = serde_json::from_value(data.get(IMPORT_FIELD)?.clone()).ok()?;
        engine.lattice_keys.verify_record(&meta.signed_bytes(tessellation, doc), &meta.sig).then_some(meta)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Backfill,
    Live,
    Reconcile,
    ReconcileArchived,
}

impl Phase {
    fn origin(self) -> &'static str {
        match self {
            Phase::Backfill => "backfill",
            Phase::Live => "live",
            Phase::Reconcile | Phase::ReconcileArchived => "reconciliation",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ImportCounts {
    pub created: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub stale: u64,
    pub rejected: u64,
    pub archived: u64,
    pub merged: u64,
}

/// A job's checkpoint and history, saved with the lattice.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportState {
    pub job_id: String,
    pub job_revision: u64,
    pub destination: String,
    #[serde(default)]
    pub fields: Vec<String>,
    pub backfill_done: bool,
    /// Live runs read changes from here (less `OVERLAP_MS`).
    pub watermark: i64,
    pub last_reconciled: Option<i64>,
    /// Run a reconciliation next, whenever it's due.
    #[serde(default)]
    pub reconcile_requested: bool,
    /// The run in progress.
    pub run: Option<String>,
    pub phase: Phase,
    pub cursor: Option<String>,
    /// A live run's query start, and the newest change it has read.
    pub window_start: i64,
    pub window_max: i64,
    pub run_started: Option<i64>,
    pub counts: ImportCounts,
    /// The last finished run.
    pub last_run: Option<String>,
    pub last_counts: ImportCounts,
    pub last_success: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
    /// The last run read less than everything it meant to.
    pub incomplete: bool,
    pub next_run: i64,
    pub updated: i64,
}

/// A record the import couldn't write, by code; its values aren't kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportReject {
    pub job_id: String,
    pub source_id: String,
    pub code: String,
    pub run: String,
    pub at: i64,
}

/// How a reconciliation marks a contact HubSpot no longer returns as active.
enum Mark<'a> {
    /// Archived, at this time if HubSpot says.
    Archived(Option<i64>),
    /// Merged into this contact.
    Merged(&'a str),
}

/// What became of one contact.
pub(crate) enum Upsert {
    Created,
    Updated,
    Unchanged,
    Stale,
    Rejected(&'static str),
}

fn state_id(job: &str) -> Ulid {
    doc_id("import-state", job)
}

fn reject_id(job: &str, source: &str) -> Ulid {
    doc_id("import-reject", &format!("{job}\0{source}"))
}

/// The engine error's kind as a reject code.
fn reject_code(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<EngineError>() {
        Some(EngineError::Forbidden(_)) => "not_permitted",
        Some(EngineError::Conflict(_)) => "conflict",
        Some(EngineError::Invalid(_)) => "invalid",
        Some(EngineError::NotFound(_)) => "not_found",
        _ => "write_failed",
    }
}

/// A contact's approved properties under their document field names. Missing ones are
/// null, so a cleared property clears the field.
fn mapped(job: &ImportJob, contact: &Contact) -> Map<String, Value> {
    job.fields
        .iter()
        .map(|property| (job.target(property).to_string(), contact.properties.get(property).cloned().unwrap_or(Value::Null)))
        .collect()
}

fn values_hash(values: &Map<String, Value>) -> String {
    // serde_json's maps are ordered, so the same values always hash the same.
    blake3::hash(Value::Object(values.clone()).to_string().as_bytes()).to_hex()[..32].to_string()
}

impl HexDBEngine {
    fn import_op(kind: TxOpKind, tessellation: &str, id: Ulid, data: Option<Value>, version: Option<crate::partitioning::DocVersion>) -> TxOperation {
        TxOperation { kind, tessellation: tessellation.into(), id: Some(id), data, ttl: None, if_version: version, if_match: None, filter: None, filter_source: None }
    }

    /// The document's current fields and version, as the integration user sees it.
    async fn imported_current(&self, tessellation: &str, id: Ulid) -> Result<Option<(Value, crate::partitioning::DocVersion)>> {
        if !self.tessellation_exists(tessellation) {
            return Ok(None);
        }
        match Box::pin(self.transaction(&[Self::import_op(TxOpKind::Get, tessellation, id, None, None)], None)).await {
            Ok(outcome) => {
                let result = outcome.value.results.into_iter().next().ok_or_else(|| anyhow::anyhow!("a get without a result"))?;
                let mut doc = result.document.unwrap_or(Value::Null);
                if let Some(map) = doc.as_object_mut() {
                    map.remove("id");
                    map.remove("_ttl");
                }
                Ok(Some((doc, result.version.unwrap_or_default())))
            }
            Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::NotFound(_))) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write one contact if it's newer than its document. Runs as the integration user.
    pub(crate) async fn upsert_contact(&self, job: &ImportJob, account: &str, contact: &Contact, origin: &str, run: &str) -> Result<Upsert> {
        let tessellation = &job.destination_tessellation;
        let id = imported_id("hubspot", account, "contacts", &contact.id);
        let values = mapped(job, contact);
        let hash = values_hash(&values);
        let meta = ImportMeta {
            provider: "hubspot".into(), account: account.into(), object: "contacts".into(), id: contact.id.clone(),
            modified: contact.modified, hash: hash.clone(), origin: origin.into(), run: run.into(), state: "active".into(),
            merged_into: None, archived_at: None, sig: String::new(),
        };
        // Another worker may write between the read and the write: the version check
        // refuses it, and the second try sees what it wrote.
        for _ in 0..2 {
            let current = match self.imported_current(tessellation, id).await {
                Ok(current) => current,
                Err(e) => return Ok(Upsert::Rejected(reject_code(&e))),
            };
            let (op, created) = match &current {
                Some((doc, version)) => {
                    if let Some(old) = ImportMeta::verify(self, tessellation, id, doc) {
                        match (old.modified, old.hash.as_str()).cmp(&(contact.modified, hash.as_str())) {
                            std::cmp::Ordering::Greater => return Ok(Upsert::Stale),
                            // A known contact HubSpot reports again (a replay) changes nothing,
                            // nor does a reconciliation of one already archived or merged.
                            std::cmp::Ordering::Equal => return Ok(Upsert::Unchanged),
                            std::cmp::Ordering::Less => {}
                        }
                    }
                    let mut patch = values.clone();
                    // A merged or archived contact HubSpot reports active again is active.
                    patch.insert(IMPORT_FIELD.into(), serde_json::to_value(meta.clone().sign(self, tessellation, id))?);
                    let mut after = doc.as_object().cloned().unwrap_or_default();
                    after.extend(patch.clone());
                    if let Err(e) = self.authorize_import_write(job, id, &Value::Object(after), Some(doc)).await {
                        return Ok(Upsert::Rejected(reject_code(&e)));
                    }
                    (Self::import_op(TxOpKind::Patch, tessellation, id, Some(Value::Object(patch)), Some(*version)), false)
                }
                None => {
                    let mut data = values.clone();
                    data.insert(IMPORT_FIELD.into(), serde_json::to_value(meta.clone().sign(self, tessellation, id))?);
                    let data = Value::Object(data);
                    if let Err(e) = self.authorize_import_write(job, id, &data, None).await {
                        return Ok(Upsert::Rejected(reject_code(&e)));
                    }
                    (Self::import_op(TxOpKind::Insert, tessellation, id, Some(data), None), true)
                }
            };
            match Box::pin(self.transaction(&[op], None)).await {
                Ok(_) => return Ok(if created { Upsert::Created } else { Upsert::Updated }),
                Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::Conflict(_))) => continue,
                Err(e) => return Ok(Upsert::Rejected(reject_code(&e))),
            }
        }
        // Still changing under us, or an insert into a row the user can't see.
        Ok(Upsert::Rejected("conflict"))
    }

    /// Mark an imported document archived or merged, keeping its values.
    async fn mark_contact(&self, job: &ImportJob, account: &str, source_id: &str, mark: Mark<'_>, run: &str) -> Result<bool> {
        let (state, merged_into, archived_at) = match mark {
            Mark::Archived(at) => ("archived", None, at),
            Mark::Merged(into) => ("merged", Some(into), None),
        };
        let tessellation = &job.destination_tessellation;
        let id = imported_id("hubspot", account, "contacts", source_id);
        for _ in 0..2 {
            let Ok(Some((doc, version))) = self.imported_current(tessellation, id).await else { return Ok(false) };
            // Only a document HexDB imported is marked; one it never wrote has nothing to mark.
            let Some(old) = ImportMeta::verify(self, tessellation, id, &doc) else { return Ok(false) };
            if old.state == state && old.merged_into.as_deref() == merged_into {
                return Ok(false);
            }
            let meta = ImportMeta { origin: "reconciliation".into(), run: run.into(), state: state.into(), merged_into: merged_into.map(str::to_string), archived_at, sig: String::new(), ..old };
            let patch = json!({ IMPORT_FIELD: meta.sign(self, tessellation, id) });
            match Box::pin(self.transaction(&[Self::import_op(TxOpKind::Patch, tessellation, id, Some(patch), Some(version))], None)).await {
                Ok(_) => return Ok(true),
                Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::Conflict(_))) => continue,
                Err(_) => return Ok(false),
            }
        }
        Ok(false)
    }

    /// The job's grants, checked for one write: the destination, the approved fields, and
    /// the integration user's current write policy.
    async fn authorize_import_write(&self, job: &ImportJob, id: Ulid, data: &Value, old: Option<&Value>) -> Result<()> {
        let tessellation = &job.destination_tessellation;
        let doc = crate::document::Document { id, tessellation: tessellation.clone(), data: crate::document::infer_fields_from_json(data), ttl: None };
        let old = old.map(|old| crate::document::Document { id, tessellation: tessellation.clone(), data: crate::document::infer_fields_from_json(old), ttl: None });
        self.authorize_integration_import(&job.id, &doc, old.as_ref()).await.map(|_| ())
    }

    pub async fn import_state(&self, job_id: &str) -> Result<Option<ImportState>> {
        self.get_system_document(IMPORT_STATE_TESSELLATION, state_id(job_id)).await?.map(|doc| read_stored(&doc)).transpose()
    }

    async fn save_import_state(&self, state: &mut ImportState) -> Result<()> {
        state.updated = now_ms();
        self.put_system_document(IMPORT_STATE_TESSELLATION, state_id(&state.job_id), serde_json::to_value(&*state)?, None).await
    }

    async fn record_rejects(&self, job: &ImportJob, rejects: Vec<(String, &'static str)>, cleared: Vec<String>, run: &str) -> Result<()> {
        let now = now_ms();
        let mut puts = Vec::new();
        for (source_id, code) in rejects {
            let reject = ImportReject { job_id: job.id.clone(), source_id: source_id.clone(), code: code.into(), run: run.into(), at: now };
            puts.push(super::stored_document(IMPORT_REJECTS_TESSELLATION, reject_id(&job.id, &source_id), &reject)?);
        }
        let deletes: Vec<(String, Ulid)> = if self.tessellation_exists(IMPORT_REJECTS_TESSELLATION) {
            cleared.iter().map(|source| (IMPORT_REJECTS_TESSELLATION.to_string(), reject_id(&job.id, source))).collect()
        } else {
            Vec::new()
        };
        if puts.is_empty() && deletes.is_empty() {
            return Ok(());
        }
        self.commit_system(puts, deletes).await
    }

    /// Run a job's import for a turn: up to `PAGES_PER_TURN` pages. Returns whether the run
    /// has more to read now.
    pub async fn run_import_turn(&self, job_id: &str) -> Result<bool> {
        let job = self.get_import_job(job_id).await?.ok_or_else(|| EngineError::NotFound("Import job not found.".into()))?;
        let connection = self.stored_connection(&job.source_connection_id).await?.ok_or_else(|| EngineError::NotFound("Integration connection not found.".into()))?.connection;
        let mut state = self.import_state(job_id).await?.unwrap_or_else(|| ImportState { job_id: job.id.clone(), ..Default::default() });
        let now = now_ms();
        if !job.enabled || !connection.enabled {
            return Ok(false);
        }
        // A changed job: another destination starts over; other fields are read again
        // in full by a reconciliation.
        if state.job_revision != job.revision {
            if state.destination != job.destination_tessellation {
                state = ImportState { job_id: job.id.clone(), ..Default::default() };
            } else if state.fields != job.fields {
                state.reconcile_requested = true;
            }
            state.job_revision = job.revision;
            state.destination.clone_from(&job.destination_tessellation);
            state.fields.clone_from(&job.fields);
        }
        let principal = match users::principal_for(self, &connection.principal_user_id, "integration").await {
            Ok(principal) if !principal.is_admin() => Arc::new(principal),
            _ => return self.import_failed(&job, &mut state, "principal_unavailable", None).await,
        };
        let credential = self.integration_credential(&job.source_connection_id).await?;
        let client = match HubSpot::new(&self.config.integrations, &credential) {
            Ok(client) => client,
            Err(failure) => return self.import_failed(&job, &mut state, &failure.code(), None).await,
        };
        if state.run.is_none() {
            let reconcile_due = job.reconcile_hours > 0 && state.last_reconciled.is_none_or(|at| now - at >= i64::from(job.reconcile_hours) * 3_600_000);
            state.phase = if !state.backfill_done {
                // Changes made while the backfill reads are picked up by the first live run.
                state.watermark = now - OVERLAP_MS;
                Phase::Backfill
            } else if state.reconcile_requested || reconcile_due {
                Phase::Reconcile
            } else {
                Phase::Live
            };
            state.run = Some(Ulid::generate().to_string());
            state.run_started = Some(now);
            state.cursor = None;
            state.counts = ImportCounts::default();
            state.window_start = (state.watermark - OVERLAP_MS).max(0);
            state.window_max = state.watermark;
        }
        let run = state.run.clone().unwrap_or_default();
        for _ in 0..PAGES_PER_TURN {
            let fetched = match state.phase {
                Phase::Backfill | Phase::Reconcile => client.list(&job.fields, false, state.cursor.as_deref(), PAGE).await,
                Phase::ReconcileArchived => client.list(&job.fields, true, state.cursor.as_deref(), PAGE).await,
                Phase::Live => client.changed_since(&job.fields, state.window_start, state.cursor.as_deref()).await,
            };
            let page: Page = match fetched {
                Ok(page) => page,
                Err(Failure::Throttled(wait)) => return self.import_failed(&job, &mut state, "throttled", Some(now_ms() + wait as i64)).await,
                Err(failure) => return self.import_failed(&job, &mut state, &failure.code(), None).await,
            };
            Box::pin(self.import_page(&job, &connection.account_id, &principal, &mut state, &page, &run)).await?;
            state.cursor = page.next.clone();
            if state.phase == Phase::Live {
                // Search pages at most 10,000 results for one query: past that, query again
                // from the newest change read.
                let offset = state.cursor.as_deref().and_then(|c| c.parse::<usize>().ok()).unwrap_or(0);
                if state.cursor.is_some() && offset + PAGE > SEARCH_LIMIT {
                    if state.window_max <= state.window_start {
                        state.incomplete = true;
                        return self.import_failed(&job, &mut state, "too_many_equal_timestamps", None).await;
                    }
                    state.window_start = state.window_max;
                    state.cursor = None;
                }
            }
            if state.cursor.is_none() {
                match state.phase {
                    Phase::Reconcile => {
                        state.phase = Phase::ReconcileArchived;
                        self.save_import_state(&mut state).await?;
                        continue;
                    }
                    Phase::Live if page.next.is_some() => {
                        // A new query window, not the end.
                        self.save_import_state(&mut state).await?;
                        continue;
                    }
                    _ => {}
                }
                return self.finish_import(&job, &mut state).await.map(|_| false);
            }
            self.save_import_state(&mut state).await?;
        }
        Ok(true)
    }

    async fn import_page(&self, job: &ImportJob, account: &str, principal: &Arc<Principal>, state: &mut ImportState, page: &Page, run: &str) -> Result<()> {
        let origin = state.phase.origin();
        let (mut rejects, mut cleared) = (Vec::new(), Vec::new());
        for contact in &page.contacts {
            if state.phase == Phase::Live {
                state.window_max = state.window_max.max(contact.modified);
            }
            if state.phase == Phase::ReconcileArchived || contact.archived {
                let archived = Box::pin(crate::access::as_caller(principal.clone(), self.mark_contact(job, account, &contact.id, Mark::Archived(contact.archived_at), run))).await?;
                state.counts.archived += u64::from(archived);
                continue;
            }
            let outcome = Box::pin(crate::access::as_caller(principal.clone(), self.upsert_contact(job, account, contact, origin, run))).await?;
            match outcome {
                Upsert::Created => state.counts.created += 1,
                Upsert::Updated => state.counts.updated += 1,
                Upsert::Unchanged => state.counts.unchanged += 1,
                Upsert::Stale => state.counts.stale += 1,
                Upsert::Rejected(code) => {
                    state.counts.rejected += 1;
                    rejects.push((contact.id.clone(), code));
                    continue;
                }
            }
            cleared.push(contact.id.clone());
            for loser in &contact.merged {
                let merged = Box::pin(crate::access::as_caller(principal.clone(), self.mark_contact(job, account, loser, Mark::Merged(&contact.id), run))).await?;
                state.counts.merged += u64::from(merged);
            }
        }
        // The page's writes are durable (each committed before this): now its record.
        self.record_rejects(job, rejects, cleared, run).await
    }

    async fn finish_import(&self, job: &ImportJob, state: &mut ImportState) -> Result<()> {
        let now = now_ms();
        match state.phase {
            Phase::Backfill => state.backfill_done = true,
            Phase::ReconcileArchived | Phase::Reconcile => {
                state.last_reconciled = state.run_started;
                state.reconcile_requested = false;
            }
            Phase::Live => state.watermark = state.watermark.max(state.window_max),
        }
        state.last_run = state.run.take();
        state.last_counts = std::mem::take(&mut state.counts);
        state.last_success = Some(now);
        state.last_error = None;
        state.last_error_at = None;
        state.incomplete = false;
        state.cursor = None;
        state.next_run = self.next_import_run(job, now);
        self.save_import_state(state).await
    }

    /// Record why a run stopped; it resumes from its checkpoint at `retry_at` or the next
    /// scheduled time.
    async fn import_failed(&self, job: &ImportJob, state: &mut ImportState, code: &str, retry_at: Option<i64>) -> Result<bool> {
        let now = now_ms();
        state.last_error = Some(code.to_string());
        state.last_error_at = Some(now);
        state.next_run = retry_at.unwrap_or_else(|| self.next_import_run(job, now));
        self.save_import_state(state).await?;
        Ok(false)
    }

    fn next_import_run(&self, job: &ImportJob, now: i64) -> i64 {
        crate::functions::Cron::parse(&job.schedule)
            .ok()
            .and_then(|cron| cron.next_after(jiff::Timestamp::from_millisecond(now).ok()?))
            .map_or(now + 3_600_000, |t| t.as_millisecond())
    }

    /// Run a job as soon as the worker can (and reconcile, if asked).
    pub async fn request_import_run(&self, job_id: &str, reconcile: bool, actor: &Principal) -> Result<ImportState> {
        actor.require_action(Action::Integrations)?;
        self.ensure_writable()?;
        let job = self.get_import_job(job_id).await?.ok_or_else(|| EngineError::NotFound("Import job not found.".into()))?;
        let mut state = self.import_state(job_id).await?.unwrap_or_else(|| ImportState { job_id: job.id.clone(), job_revision: job.revision, destination: job.destination_tessellation.clone(), fields: job.fields.clone(), ..Default::default() });
        state.next_run = 0;
        state.reconcile_requested |= reconcile;
        self.save_import_state(&mut state).await?;
        self.audit(&actor.login, "integration.import.run", job_id, json!({ "reconcile": reconcile })).await;
        self.integration_imports.notify_one();
        Ok(state)
    }

    /// A job's status: its checkpoint, last run, lag and rejected records (codes only).
    pub async fn import_status(&self, job_id: &str, actor: &Principal) -> Result<Value> {
        actor.require_action(Action::Integrations)?;
        let job = self.get_import_job(job_id).await?.ok_or_else(|| EngineError::NotFound("Import job not found.".into()))?;
        let state = self.import_state(job_id).await?.unwrap_or_default();
        let mut rejects = Vec::new();
        if self.tessellation_exists(IMPORT_REJECTS_TESSELLATION) {
            let mut after = None;
            loop {
                let page = self.list_documents(IMPORT_REJECTS_TESSELLATION, after, 500).await?;
                for doc in &page.documents {
                    if let Ok(reject) = read_stored::<ImportReject>(doc) {
                        if reject.job_id == job.id && rejects.len() < REJECTS_SHOWN {
                            rejects.push(reject);
                        }
                    }
                }
                match page.next {
                    Some(next) if rejects.len() < REJECTS_SHOWN => after = Some(next),
                    _ => break,
                }
            }
        }
        let now = now_ms();
        let error = state.last_error.clone();
        Ok(json!({
            "job_id": job.id,
            "phase": state.run.as_ref().map(|_| state.phase),
            "running": state.run.is_some(),
            "backfill_done": state.backfill_done,
            "counts": state.counts,
            "last_run": state.last_run,
            "last_counts": state.last_counts,
            "last_success": state.last_success,
            "last_reconciled": state.last_reconciled,
            // How far behind HubSpot the copy may be: changes since the watermark aren't read yet.
            "lag_ms": state.backfill_done.then(|| (now - state.watermark).max(0)),
            "last_error": error,
            "last_error_at": state.last_error_at,
            "recovery": error.as_deref().and_then(Failure::recovery),
            "incomplete": state.incomplete,
            "next_run": state.next_run,
            "rejected": rejects,
        }))
    }

    /// The first few contacts as the job would import them, masked as `actor` may read
    /// the destination. Nothing is written.
    pub async fn preview_import(&self, job_id: &str, actor: &Principal) -> Result<Value> {
        actor.require_action(Action::Integrations)?;
        let job = self.get_import_job(job_id).await?.ok_or_else(|| EngineError::NotFound("Import job not found.".into()))?;
        actor.require(crate::auth::Permission::Read, &job.destination_tessellation)?;
        let credential = self.integration_credential(&job.source_connection_id).await?;
        let client = HubSpot::new(&self.config.integrations, &credential).map_err(|f| EngineError::Forbidden(format!("HubSpot can't be reached ({}).", f.code())))?;
        let page = client.list(&job.fields, false, None, 5).await.map_err(|f| EngineError::Unavailable(format!("HubSpot didn't answer with contacts ({}).", f.code())))?;
        let scope = actor.scope(&job.destination_tessellation, Action::Read);
        let account = self.stored_connection(&job.source_connection_id).await?.map(|c| c.connection.account_id).unwrap_or_default();
        let documents: Vec<Value> = page
            .contacts
            .iter()
            .map(|contact| {
                let id = imported_id("hubspot", &account, "contacts", &contact.id);
                let doc = crate::document::Document { id, tessellation: job.destination_tessellation.clone(), data: crate::document::infer_fields_from_json(&Value::Object(mapped(&job, contact))), ttl: None };
                json!({ "id": id.to_string(), "source_id": contact.id, "modified": contact.modified, "fields": scope.mask(doc).data_json() })
            })
            .collect();
        Ok(json!({ "documents": documents, "api_version": super::hubspot::API_VERSION }))
    }

    /// Forget a deleted job's checkpoint and rejects.
    pub(crate) async fn forget_import(&self, job_id: &str) -> Result<()> {
        self.delete_system_document(IMPORT_STATE_TESSELLATION, state_id(job_id)).await?;
        if !self.tessellation_exists(IMPORT_REJECTS_TESSELLATION) {
            return Ok(());
        }
        let mut deletes = Vec::new();
        let mut after = None;
        loop {
            let page = self.list_documents(IMPORT_REJECTS_TESSELLATION, after, 500).await?;
            deletes.extend(page.documents.iter().filter(|d| read_stored::<ImportReject>(d).is_ok_and(|r| r.job_id == job_id)).map(|d| (IMPORT_REJECTS_TESSELLATION.to_string(), d.id)));
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        if deletes.is_empty() {
            return Ok(());
        }
        self.commit_system(Vec::new(), deletes).await
    }

    /// Jobs due to run now.
    async fn due_imports(&self) -> Result<Vec<String>> {
        let now = now_ms();
        let mut due = Vec::new();
        for job in self.list_import_jobs().await? {
            if !job.enabled {
                continue;
            }
            let state = self.import_state(&job.id).await?;
            if state.as_ref().is_none_or(|s| s.run.is_some() || s.next_run <= now) {
                due.push(job.id);
            }
        }
        Ok(due)
    }
}

/// Imports run on partition 0's Overseer, where their configuration and checkpoints live.
pub fn spawn_import_worker(engine: Arc<HexDBEngine>, shutdown: tokio::sync::watch::Receiver<()>) {
    let worker = engine.clone();
    crate::tasks::supervise("integration imports", shutdown.clone(), move || {
        let (engine, mut shutdown) = (worker.clone(), shutdown.clone());
        async move {
            loop {
                let mut more = false;
                if engine.is_writable() && engine.my_partition().unwrap_or(0) == 0 {
                    match engine.due_imports().await {
                        Ok(jobs) => {
                            for job in jobs {
                                match engine.run_import_turn(&job).await {
                                    Ok(again) => more |= again,
                                    Err(e) => tracing::warn!("⚠️ Import {} failed: {:#}", job, e),
                                }
                            }
                        }
                        Err(e) => tracing::warn!("⚠️ Import scheduling failed: {:#}", e),
                    }
                }
                let wait = if more { Duration::from_millis(10) } else { Duration::from_secs(15) };
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = engine.integration_imports.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        }
    });
}

/// Check a job's fields against HubSpot's naming before it's saved.
pub(super) fn check_job(job: &ImportJob) -> Result<()> {
    let property = |p: &str| !p.is_empty() && p.len() <= 100 && p.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_');
    if job.fields.iter().any(|p| !property(p)) || job.fields.iter().any(|p| p == MODIFIED || p == MERGED) {
        bail!(invalid("Import fields are HubSpot property names (lower case, digits and _), without lastmodifieddate or hs_merged_object_ids, which are always read."));
    }
    Ok(())
}
