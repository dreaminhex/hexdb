// HexDB Core Engine: file approvals (design/file-approvals.md)
//
// With approvals on for a files tessellation, an upload (a new file, or a new
// version) doesn't change the tessellation. Its content is stored, scanned and
// replicated as usual, but its document waits as a submission in
// `_approvals`, a replicated system tessellation, so nothing pending can be
// found, searched, linked or downloaded through the tessellation. Reviewers
// approve or decline it and discuss it in threads. When it has the approvals
// its rule requires and no open thread, it goes live: the file (or its new
// version) commits in the same batch as the submission's change to
// `approved`, as the uploader, as if they'd uploaded it then.
//
// Rules live in one document in `_approval_rules`: a lattice default
// (reviewers by email, approvals required) and, per files tessellation, whether
// approvals are on and its own reviewers or count. Off unless turned on.

use super::{as_map, document, invalid, not_found, now_text, FileContent, Staged, UploadOptions, UploadResult};
use crate::{
    access::{caller, Scope},
    auth::Principal,
    blobs::{self, Pins},
    document::Document,
    engine::{writes::BatchItem, EngineError, HexDBEngine, MAX_WRITE_RETRIES},
    files::{self, Manifest},
    hex::DocKey,
    wal::WalOp,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, sync::Arc};
use ulid::Ulid;

pub use crate::files::APPROVALS_TESSELLATION;
/// The approval rules (one document).
pub const APPROVAL_RULES_TESSELLATION: &str = "_approval_rules";

const MAX_REVIEWERS: usize = 50;
const MAX_REQUIRED: u32 = 50;
const MAX_COMMENT: usize = 10_000;
const MAX_THREADS: usize = 200;
const MAX_REPLIES: usize = 500;

fn rules_id() -> Ulid {
    Ulid::from(1u128)
}

fn one() -> u32 {
    1
}

/// The lattice's approval rules.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRules {
    /// What a tessellation with approvals on uses unless it sets its own.
    #[serde(default)]
    pub default: RuleDefaults,
    /// Per files tessellation.
    #[serde(default)]
    pub tessellations: BTreeMap<String, TessRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleDefaults {
    /// Reviewers' email addresses (each a lattice user's).
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// Approvals a submission needs.
    #[serde(default = "one")]
    pub required: u32,
}

impl Default for RuleDefaults {
    fn default() -> Self {
        RuleDefaults { reviewers: Vec::new(), required: 1 }
    }
}

/// One files tessellation's rule.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TessRule {
    /// Approvals on (off by default).
    #[serde(default)]
    pub enabled: bool,
    /// Its own reviewers (none: the default's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewers: Option<Vec<String>>,
    /// Its own count (none: the default's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<u32>,
}

/// The rule a tessellation with approvals on applies.
#[derive(Debug, Clone)]
pub struct Rule {
    pub reviewers: Vec<String>,
    pub required: u32,
}

/// An upload about to become a submission.
pub(crate) struct NewSubmission<'a> {
    pub tess: &'a str,
    pub path: &'a str,
    pub name: &'a str,
    pub options: &'a UploadOptions,
    pub size: u64,
    pub sha256: &'a str,
    pub content_type: &'a str,
    pub content: &'a Value,
    pub scan: Option<&'a Value>,
}

/// An approved submission going live: its record, written with the file.
pub(crate) struct Approving {
    id: Ulid,
    seq: u64,
    map: Map<String, Value>,
}

impl Approving {
    /// The ID reserved for a new file at submission (in the submission's slice).
    pub(crate) fn new_file_id(&self) -> Option<Ulid> {
        self.map.get("base_version").filter(|v| v.is_null()).and(self.map.get("file_id")).and_then(Value::as_str).and_then(|id| Ulid::from_string(id).ok())
    }

    /// The submission's record once file `file_id` is live at `version`.
    pub(crate) fn record(&self, file_id: Ulid, version: u64) -> BatchItem {
        let mut map = self.map.clone();
        map.insert("status".into(), json!("approved"));
        map.insert("file_id".into(), json!(file_id.to_string()));
        map.insert("live_version".into(), json!(version));
        map.insert("decided_at".into(), json!(now_text()));
        // The file references the content now; the record no longer keeps it.
        map.remove("content");
        let doc = document(APPROVALS_TESSELLATION, self.id, map, None);
        BatchItem { key: DocKey::new(APPROVALS_TESSELLATION, self.id), op: WalOp::Put(doc), expected_seq: Some(self.seq) }
    }
}

/// A submission ID in `slice` (of the approvals tessellation). About 64 draws.
fn id_in_slice(slice: u32) -> Ulid {
    loop {
        let id = Ulid::generate();
        if crate::slicing::slice_of(APPROVALS_TESSELLATION, id) == slice {
            return id;
        }
    }
}

fn text<'a>(map: &'a Map<String, Value>, key: &str) -> &'a str {
    map.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn conflict() -> anyhow::Error {
    EngineError::Conflict("The submission is being changed concurrently; try again.".into()).into()
}

fn forbidden(message: impl Into<String>) -> anyhow::Error {
    EngineError::Forbidden(message.into()).into()
}

fn me() -> Result<Arc<Principal>> {
    caller().ok_or_else(|| forbidden("Approvals need a signed-in user."))
}

fn comment_body(body: &str) -> Result<String> {
    let body = body.trim();
    if body.is_empty() || body.chars().count() > MAX_COMMENT {
        return Err(invalid(format!("A comment is 1 to {} characters.", MAX_COMMENT)));
    }
    Ok(body.to_string())
}

/// Logins of the submission's reviewers.
fn reviewer_logins(map: &Map<String, Value>) -> Vec<String> {
    map.get("reviewers").and_then(Value::as_array).into_iter().flatten().filter_map(|r| r.get("login").and_then(Value::as_str)).map(String::from).collect()
}

/// Approvals that count: one per current reviewer, never the uploader's.
fn approval_count(map: &Map<String, Value>) -> usize {
    let reviewers = reviewer_logins(map);
    let uploader = text(map, "uploaded_by");
    let mut approvers: Vec<&str> = map
        .get("decisions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|d| d.get("decision").and_then(Value::as_str) == Some("approve"))
        .filter_map(|d| d.get("by").and_then(Value::as_str))
        .filter(|by| *by != uploader && reviewers.iter().any(|r| r == by))
        .collect();
    approvers.sort_unstable();
    approvers.dedup();
    approvers.len()
}

fn open_threads(map: &Map<String, Value>) -> usize {
    map.get("threads").and_then(Value::as_array).into_iter().flatten().filter(|t| t.get("resolved").and_then(Value::as_bool) != Some(true)).count()
}

fn required(map: &Map<String, Value>) -> usize {
    map.get("required").and_then(Value::as_u64).unwrap_or(1) as usize
}

/// Why a pending submission isn't live yet, if it's ready: none.
fn waiting_on(map: &Map<String, Value>) -> Option<String> {
    let eligible = reviewer_logins(map).iter().filter(|r| r.as_str() != text(map, "uploaded_by")).count();
    let (have, need) = (approval_count(map), required(map));
    if eligible < need {
        return Some(format!("It needs {} approvals but has only {} reviewers besides its uploader; an administrator must add reviewers.", need, eligible));
    }
    if have < need {
        return Some(format!("{} of {} approvals.", have, need));
    }
    match open_threads(map) {
        0 => None,
        n => Some(format!("{} open thread(s) to resolve.", n)),
    }
}

/// A submission as the API shows it.
fn view(doc: &Document) -> Value {
    let map = as_map(doc);
    let mut out = map.clone();
    out.remove("content");
    out.remove("uploaded_by_id");
    out.insert("id".into(), json!(doc.id.to_string()));
    out.insert("approvals".into(), json!(approval_count(&map)));
    out.insert("open_threads".into(), json!(open_threads(&map)));
    if text(&map, "status") == "pending" {
        out.insert("waiting_on".into(), json!(waiting_on(&map)));
    }
    Value::Object(out)
}

/// True for an address on a domain reserved never to deliver (RFC 2606, 6761, 6762):
/// demo and test users' addresses, which approval emails skip.
fn undeliverable(email: &str) -> bool {
    let domain = email.rsplit_once('@').map(|(_, d)| d.trim_end_matches('.').to_ascii_lowercase()).unwrap_or_default();
    ["test", "example", "invalid", "localhost", "local"].iter().any(|tld| domain == *tld || domain.ends_with(&format!(".{}", tld)))
        || ["example.com", "example.net", "example.org"].iter().any(|d| domain == *d || domain.ends_with(&format!(".{}", d)))
}

/// What happened to a submission, for the emails it sends ([`HexDBEngine::notify_approval`]).
#[derive(Debug, Clone)]
pub enum ApprovalEvent {
    /// To its reviewers (not its uploader).
    Submitted,
    /// It went live: to its uploader.
    Approved,
    /// To its uploader.
    Declined,
    /// To its uploader.
    RolledBack,
    /// A new comment (`body`): to the other participants.
    Comment { body: String },
}

/// The caller's part in a submission.
struct Part {
    admin: bool,
    uploader: bool,
    reviewer: bool,
}

impl Part {
    fn of(principal: &Principal, map: &Map<String, Value>) -> Part {
        Part {
            admin: principal.is_admin(),
            uploader: text(map, "uploaded_by") == principal.login,
            reviewer: reviewer_logins(map).contains(&principal.login),
        }
    }

    fn sees(&self) -> bool {
        self.admin || self.uploader || self.reviewer
    }
}

impl HexDBEngine {
    // -----------------------------------------------------------------------
    // Rules
    // -----------------------------------------------------------------------

    /// The approval rules (defaults if none were saved).
    pub async fn approval_rules(&self) -> Result<ApprovalRules> {
        match self.get_system_document(APPROVAL_RULES_TESSELLATION, rules_id()).await? {
            Some(doc) => Ok(serde_json::from_value(doc.data_json()).unwrap_or_default()),
            None => Ok(ApprovalRules::default()),
        }
    }

    /// The rule `tess` applies, if approvals are on for it.
    pub async fn approval_rule(&self, tess: &str) -> Result<Option<Rule>> {
        if !self.tessellation_exists(APPROVAL_RULES_TESSELLATION) {
            return Ok(None);
        }
        let rules = self.approval_rules().await?;
        Ok(rules.tessellations.get(tess).filter(|t| t.enabled).map(|t| Rule {
            reviewers: t.reviewers.clone().unwrap_or_else(|| rules.default.reviewers.clone()),
            required: t.required.unwrap_or(rules.default.required),
        }))
    }

    /// Replace the approval rules (administrators). Reviewer addresses must be
    /// lattice users'. Turning a tessellation's approvals off leaves its pending
    /// submissions pending. Audited.
    pub async fn set_approval_rules(&self, mut rules: ApprovalRules, by: &str) -> Result<ApprovalRules> {
        self.ensure_writable()?;
        let users = crate::users::list_users(self).await?;
        let known = |email: &str| users.iter().any(|u| u.email_address.eq_ignore_ascii_case(email));
        let check = |reviewers: &mut Vec<String>, required: u32, what: &str| -> Result<()> {
            for r in reviewers.iter_mut() {
                *r = r.trim().to_ascii_lowercase();
            }
            reviewers.sort();
            reviewers.dedup();
            reviewers.retain(|r| !r.is_empty());
            if reviewers.len() > MAX_REVIEWERS {
                return Err(invalid(format!("{}: at most {} reviewers.", what, MAX_REVIEWERS)));
            }
            if let Some(unknown) = reviewers.iter().find(|r| !known(r)) {
                return Err(invalid(format!("{}: '{}' isn't the email address of a user of this lattice.", what, unknown)));
            }
            if required == 0 || required > MAX_REQUIRED {
                return Err(invalid(format!("{}: approvals required is 1 to {}.", what, MAX_REQUIRED)));
            }
            Ok(())
        };
        let default_required = rules.default.required;
        check(&mut rules.default.reviewers, default_required, "The default")?;
        for (tess, rule) in rules.tessellations.iter_mut() {
            if !self.tessellation_info(tess).is_some_and(|i| i.is_files()) {
                return Err(invalid(format!("'{}' isn't a files tessellation.", tess)));
            }
            let required = rule.required.unwrap_or(default_required);
            match &mut rule.reviewers {
                Some(reviewers) => check(reviewers, required, tess)?,
                None => check(&mut Vec::new(), required, tess)?,
            }
            let count = rule.reviewers.as_ref().unwrap_or(&rules.default.reviewers).len();
            if rule.enabled && count < required as usize {
                return Err(invalid(format!("'{}' needs {} approvals but has {} reviewers.", tess, required, count)));
            }
        }
        rules.tessellations.retain(|_, r| *r != TessRule::default());
        self.put_system_document(APPROVAL_RULES_TESSELLATION, rules_id(), serde_json::to_value(&rules)?, None).await?;
        self.audit(by, "files.approval_rules", "approvals", serde_json::to_value(&rules)?).await;
        Ok(rules)
    }

    // -----------------------------------------------------------------------
    // Submissions
    // -----------------------------------------------------------------------

    /// Keep an upload as a submission under `rule` (from `commit_file`: its
    /// content is durable and scanned). `read` and `write` are the uploader's.
    pub(crate) async fn submit_file(&self, rule: Rule, new: NewSubmission<'_>, read: &Scope, write: &Scope) -> Result<UploadResult> {
        let principal = me()?;
        let existing = self.find_file(new.tess, new.path, new.name).await?;
        let base_version = match &existing {
            Some((previous, _)) => {
                if !write.allows(previous) {
                    return Err(EngineError::Conflict(format!("A file named '{}' exists in {} outside what your role may change.", new.name, new.path)).into());
                }
                let map = as_map(previous);
                if text(&map, "sha256") == new.sha256 && map.get("size").and_then(Value::as_u64) == Some(new.size) {
                    return Ok(UploadResult { document: read.mask(previous.clone()), created: false, unchanged: true, pending: false });
                }
                map.get("version").and_then(Value::as_u64)
            }
            None => {
                let probe = json!({ "name": new.name, "path": new.path, "size": new.size, "content_type": new.content_type, "uploaded_by": principal.login });
                let Value::Object(probe) = probe else { unreachable!() };
                if !write.allows(&document(new.tess, Ulid::nil(), probe, None)) {
                    return Err(forbidden(format!("Your role may not store this file in '{}'.", new.tess)));
                }
                None
            }
        };
        // A new file's ID is reserved now; the submission's is drawn in the same slice, so
        // on a partitioned lattice both are in one partition and move together.
        let file_id = existing.as_ref().map(|(d, _)| d.id).unwrap_or_else(|| self.new_document_id(new.tess));
        // The quota is charged when it goes live; checked now, with the uploader's other
        // pending uploads, so a submission that couldn't be stored isn't reviewed for
        // nothing and pending uploads can't pile up past the quota.
        let pending = self.pending_usage(&principal.login).await?;
        self.check_quota_with(&principal.login, new.tess, new.size, existing.is_none(), pending).await?;
        let users = crate::users::list_users(self).await?;
        let reviewers: Vec<Value> = rule
            .reviewers
            .iter()
            .filter_map(|email| users.iter().find(|u| u.email_address.eq_ignore_ascii_case(email)))
            .map(|u| json!({ "login": u.login, "email": u.email_address }))
            .collect();
        let now = now_text();
        let modified = new.options.modified_at.map(super::time_text).unwrap_or_else(|| now.clone());
        let created = new.options.created_at.map(super::time_text).unwrap_or_else(|| modified.clone());
        let map = json!({
            "status": "pending",
            "tessellation": new.tess, "path": new.path, "name": new.name,
            "file_id": file_id.to_string(), "base_version": base_version,
            "size": new.size, "content_type": new.content_type, "sha256": new.sha256, "content": new.content, "scan": new.scan,
            "created_at": created, "modified_at": modified,
            "uploaded_at": now, "uploaded_by": principal.login, "uploaded_by_id": principal.user_id,
            "reviewers": reviewers, "required": rule.required, "decisions": [], "threads": [],
        });
        let Value::Object(map) = map else { unreachable!() };
        let id = id_in_slice(crate::slicing::slice_of(new.tess, file_id));
        self.ensure_system_tessellation(APPROVALS_TESSELLATION)?;
        let doc = document(APPROVALS_TESSELLATION, id, map, None);
        if !self.commit(vec![BatchItem { key: DocKey::new(APPROVALS_TESSELLATION, id), op: WalOp::Put(doc.clone()), expected_seq: Some(0) }]).await? {
            return Err(conflict());
        }
        self.audit(&principal.login, "file.submitted", &format!("{}{}", new.path, new.name), json!({ "tessellation": new.tess, "submission": id.to_string(), "sha256": new.sha256, "size": new.size }))
            .await;
        Ok(UploadResult { document: doc, created: existing.is_none(), unchanged: false, pending: true })
    }

    async fn read_submission(&self, id: &str) -> Result<(Document, u64, Map<String, Value>)> {
        let missing = || not_found(format!("No submission '{}'.", id));
        let ulid = Ulid::from_string(id).map_err(|_| missing())?;
        if !self.tessellation_exists(APPROVALS_TESSELLATION) {
            return Err(missing());
        }
        let (doc, seq) = self.read_latest(&DocKey::new(APPROVALS_TESSELLATION, ulid)).await?;
        let doc = doc.ok_or_else(missing)?;
        let map = as_map(&doc);
        Ok((doc, seq, map))
    }

    /// A submission the caller takes part in (its uploader, a reviewer, or an administrator).
    async fn my_submission(&self, id: &str) -> Result<(Arc<Principal>, Document, u64, Map<String, Value>, Part)> {
        let principal = me()?;
        let (doc, seq, map) = self.read_submission(id).await?;
        let part = Part::of(&principal, &map);
        if !part.sees() {
            return Err(not_found(format!("No submission '{}'.", id)));
        }
        Ok((principal, doc, seq, map, part))
    }

    /// One submission, for its participants.
    pub async fn submission(&self, id: &str) -> Result<Value> {
        let (_, doc, _, _, _) = self.my_submission(id).await?;
        Ok(view(&doc))
    }

    /// Submissions the caller takes part in, newest first, optionally only one
    /// status or tessellation. `waiting`: only those waiting for the caller's decision.
    pub async fn submissions(&self, status: Option<&str>, tess: Option<&str>, waiting: bool) -> Result<Vec<Value>> {
        let principal = me()?;
        if !self.tessellation_exists(APPROVALS_TESSELLATION) {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let page = self.list_documents(APPROVALS_TESSELLATION, after, 1000).await?;
            for doc in &page.documents {
                let map = as_map(doc);
                let part = Part::of(&principal, &map);
                if !part.sees() || status.is_some_and(|s| s != text(&map, "status")) || tess.is_some_and(|t| t != text(&map, "tessellation")) {
                    continue;
                }
                if waiting && !(part.reviewer && !part.uploader && text(&map, "status") == "pending" && !Self::decided_by(&map, &principal.login)) {
                    continue;
                }
                out.push(view(doc));
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        out.reverse();
        Ok(out)
    }

    fn decided_by(map: &Map<String, Value>, login: &str) -> bool {
        map.get("decisions").and_then(Value::as_array).into_iter().flatten().any(|d| d.get("by").and_then(Value::as_str) == Some(login))
    }

    /// What `login`'s pending submissions would add to their quota usage (in this
    /// partition: a submission is in its file's).
    async fn pending_usage(&self, login: &str) -> Result<super::quotas::QuotaUsage> {
        let mut usage = super::quotas::QuotaUsage::default();
        if !self.tessellation_exists(APPROVALS_TESSELLATION) {
            return Ok(usage);
        }
        let filter = crate::filter::Filter::parse(&json!({ "uploaded_by": login, "status": "pending" }))?;
        for doc in self.matching_documents(APPROVALS_TESSELLATION, &filter).await? {
            let map = as_map(&doc);
            usage.bytes += map.get("size").and_then(Value::as_u64).unwrap_or(0);
            usage.files += u64::from(map.get("base_version").is_none_or(Value::is_null));
        }
        Ok(usage)
    }

    /// Pending submissions in `tess` (to warn before turning its approvals off).
    pub async fn pending_submissions(&self, tess: &str) -> Result<usize> {
        if !self.tessellation_exists(APPROVALS_TESSELLATION) {
            return Ok(0);
        }
        let filter = crate::filter::Filter::parse(&json!({ "tessellation": tess, "status": "pending" }))?;
        Ok(self.matching_documents(APPROVALS_TESSELLATION, &filter).await?.len())
    }

    /// A submission's content, for its participants, while it still holds it
    /// (pending, or declined until its record expires).
    pub async fn submission_content(&self, id: &str) -> Result<FileContent> {
        let (_, doc, _, map, _) = self.my_submission(id).await?;
        let manifest_id = map
            .get("content")
            .and_then(|c| c.get("manifest"))
            .and_then(Value::as_str)
            .and_then(blobs::parse_chunk_id)
            .ok_or_else(|| not_found("This submission's content is in its file now (or gone)."))?;
        Ok(FileContent {
            id: doc.id,
            name: text(&map, "name").into(),
            content_type: text(&map, "content_type").into(),
            size: map.get("size").and_then(Value::as_u64).unwrap_or(0),
            sha256: text(&map, "sha256").into(),
            version: 0,
            modified_at: map.get("modified_at").and_then(Value::as_str).map(String::from),
            manifest: Manifest::decode(&self.read_file_chunk(manifest_id).await?)?,
        })
    }

    /// Commit `map` as the submission's new record (expected at `seq`).
    async fn save_submission(&self, id: Ulid, seq: u64, map: Map<String, Value>, ttl: Option<i64>) -> Result<bool> {
        let doc = document(APPROVALS_TESSELLATION, id, map, ttl);
        self.commit(vec![BatchItem { key: DocKey::new(APPROVALS_TESSELLATION, id), op: WalOp::Put(doc), expected_seq: Some(seq) }]).await
    }

    /// Expiry for a declined or withdrawn submission's record (and its content): the trash's.
    fn closed_ttl(&self) -> Option<i64> {
        Some(jiff::Timestamp::now().as_millisecond() + (self.config.files.trash_days.max(1) as i64) * 86_400_000)
    }

    /// Save `map` (from the record at `seq`), and if it's pending and ready, make it live.
    async fn advance(&self, id: Ulid, seq: u64, map: Map<String, Value>) -> Result<bool> {
        if text(&map, "status") == "pending" && waiting_on(&map).is_none() {
            return self.publish_submission(id, seq, map).await;
        }
        self.save_submission(id, seq, map, None).await
    }

    /// Make an approved submission live, as its uploader: the file (or its new
    /// version) commits with the record. False if the record changed meanwhile.
    async fn publish_submission(&self, id: Ulid, seq: u64, map: Map<String, Value>) -> Result<bool> {
        let tess = text(&map, "tessellation").to_string();
        self.files_tessellation(&tess)?;
        let content = map.get("content").cloned().unwrap_or(Value::Null);
        let manifest_id = content.get("manifest").and_then(Value::as_str).and_then(blobs::parse_chunk_id).ok_or_else(|| anyhow::anyhow!("The submission has no content."))?;
        let manifest = Manifest::decode(&self.read_file_chunk(manifest_id).await?)?;
        let staged = Staged {
            manifest,
            size: map.get("size").and_then(Value::as_u64).unwrap_or(0),
            sha256: text(&map, "sha256").into(),
            content_type: text(&map, "content_type").into(),
            compressed: content.get("compressed").and_then(Value::as_bool).unwrap_or(false),
        };
        let parse = |key: &str| map.get(key).and_then(Value::as_str).and_then(|t| t.parse::<jiff::Timestamp>().ok()).map(crate::clock::UtcTime);
        let options = UploadOptions { content_type: None, created_at: parse("created_at"), modified_at: parse("modified_at") };
        let uploader = crate::users::principal_for(self, text(&map, "uploaded_by_id"), "approval")
            .await
            .map_err(|e| EngineError::Conflict(format!("The submission can't go live as its uploader ({:#}); decline it and upload it again.", e)))?;
        let scanned = map.get("scan").filter(|s| !s.is_null()).cloned();
        let (path, name) = (text(&map, "path").to_string(), text(&map, "name").to_string());
        let approving = Approving { id, seq, map };
        let pins = Pins::new(self.blobs.clone());
        let committed = crate::access::as_caller(Arc::new(uploader), self.commit_file(&tess, &path, &name, &options, staged, pins, scanned, Some(approving))).await;
        match committed {
            Ok(result) => {
                self.audit("system", "file.published", &format!("{}{}", path, name), json!({ "tessellation": tess, "submission": id.to_string(), "id": result.document.id.to_string() })).await;
                Ok(true)
            }
            Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::Conflict(m)) if m.contains("concurrently") || m.contains("meanwhile")) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Approve or decline a pending submission (one of its reviewers, never its
    /// uploader). One decline declines it. The approval that completes the rule
    /// makes it live, unless a thread is still open. Audited.
    pub async fn decide_submission(&self, id: &str, approve: bool, note: Option<&str>) -> Result<Value> {
        let note = note.map(comment_body).transpose()?;
        for _ in 0..MAX_WRITE_RETRIES {
            let (principal, doc, seq, mut map, part) = self.my_submission(id).await?;
            if !part.reviewer {
                return Err(forbidden("Only the submission's reviewers can approve or decline it."));
            }
            if part.uploader {
                return Err(forbidden("You can't approve or decline your own upload."));
            }
            if text(&map, "status") != "pending" {
                return Err(EngineError::Conflict(format!("The submission is {}, not pending.", text(&map, "status"))).into());
            }
            if Self::decided_by(&map, &principal.login) {
                return Err(EngineError::Conflict("You've already decided this submission.".into()).into());
            }
            let decision = json!({ "by": principal.login, "decision": if approve { "approve" } else { "decline" }, "at": now_text(), "note": note });
            if let Some(Value::Array(decisions)) = map.get_mut("decisions") {
                decisions.push(decision);
            }
            let saved = if approve {
                self.advance(doc.id, seq, map).await?
            } else {
                map.insert("status".into(), json!("declined"));
                map.insert("decided_at".into(), json!(now_text()));
                self.save_submission(doc.id, seq, map, self.closed_ttl()).await?
            };
            if saved {
                let action = if approve { "file.approved" } else { "file.declined" };
                let (doc, _, map) = self.read_submission(id).await?;
                self.audit(&principal.login, action, &format!("{}{}", text(&map, "path"), text(&map, "name")), json!({ "tessellation": text(&map, "tessellation"), "submission": id, "note": note }))
                    .await;
                return Ok(view(&doc));
            }
        }
        Err(conflict())
    }

    /// Withdraw a pending submission (its uploader or an administrator). Audited.
    pub async fn withdraw_submission(&self, id: &str) -> Result<Value> {
        for _ in 0..MAX_WRITE_RETRIES {
            let (principal, doc, seq, mut map, part) = self.my_submission(id).await?;
            if !(part.uploader || part.admin) {
                return Err(forbidden("Only the uploader or an administrator can withdraw a submission."));
            }
            if text(&map, "status") != "pending" {
                return Err(EngineError::Conflict(format!("The submission is {}, not pending.", text(&map, "status"))).into());
            }
            map.insert("status".into(), json!("withdrawn"));
            map.insert("decided_at".into(), json!(now_text()));
            map.insert("withdrawn_by".into(), json!(principal.login));
            let target = format!("{}{}", text(&map, "path"), text(&map, "name"));
            let tess = text(&map, "tessellation").to_string();
            let ttl = self.closed_ttl();
            if self.save_submission(doc.id, seq, map, ttl).await? {
                self.audit(&principal.login, "file.withdrawn", &target, json!({ "tessellation": tess, "submission": id })).await;
                return self.submission(id).await;
            }
        }
        Err(conflict())
    }

    /// Replace a pending submission's reviewers (administrators), e.g. when it
    /// can't reach its count. Decisions by reviewers no longer listed stop counting.
    pub async fn set_submission_reviewers(&self, id: &str, emails: &[String]) -> Result<Value> {
        let users = crate::users::list_users(self).await?;
        let mut reviewers = Vec::new();
        for email in emails {
            let user = users.iter().find(|u| u.email_address.eq_ignore_ascii_case(email.trim())).ok_or_else(|| invalid(format!("'{}' isn't the email address of a user of this lattice.", email)))?;
            reviewers.push(json!({ "login": user.login, "email": user.email_address }));
        }
        reviewers.dedup();
        if reviewers.len() > MAX_REVIEWERS {
            return Err(invalid(format!("At most {} reviewers.", MAX_REVIEWERS)));
        }
        for _ in 0..MAX_WRITE_RETRIES {
            let (principal, doc, seq, mut map, part) = self.my_submission(id).await?;
            if !part.admin {
                return Err(forbidden("Only administrators can change a submission's reviewers."));
            }
            if text(&map, "status") != "pending" {
                return Err(EngineError::Conflict(format!("The submission is {}, not pending.", text(&map, "status"))).into());
            }
            map.insert("reviewers".into(), json!(reviewers));
            let target = format!("{}{}", text(&map, "path"), text(&map, "name"));
            if self.advance(doc.id, seq, map).await? {
                self.audit(&principal.login, "file.reviewers_changed", &target, json!({ "submission": id, "reviewers": emails })).await;
                return self.submission(id).await;
            }
        }
        Err(conflict())
    }

    /// Start a thread on a submission, or reply to one (`thread`). Its uploader,
    /// reviewers and administrators can. A reply reopens nothing. Audited.
    pub async fn comment_on_submission(&self, id: &str, thread: Option<&str>, body: &str) -> Result<Value> {
        let body = comment_body(body)?;
        for _ in 0..MAX_WRITE_RETRIES {
            let (principal, doc, seq, mut map, _) = self.my_submission(id).await?;
            let now = now_text();
            let Some(Value::Array(threads)) = map.get_mut("threads") else { return Err(anyhow::anyhow!("The submission has no threads.")) };
            match thread {
                None => {
                    if threads.len() >= MAX_THREADS {
                        return Err(invalid(format!("A submission has at most {} threads.", MAX_THREADS)));
                    }
                    threads.push(json!({ "id": Ulid::generate().to_string(), "by": principal.login, "at": now, "body": body, "resolved": false, "replies": [] }));
                }
                Some(thread_id) => {
                    let found = threads.iter_mut().find(|t| t.get("id").and_then(Value::as_str) == Some(thread_id)).ok_or_else(|| not_found(format!("No thread '{}'.", thread_id)))?;
                    let Some(Value::Array(replies)) = found.get_mut("replies") else { return Err(anyhow::anyhow!("The thread has no replies.")) };
                    if replies.len() >= MAX_REPLIES {
                        return Err(invalid(format!("A thread has at most {} replies.", MAX_REPLIES)));
                    }
                    replies.push(json!({ "by": principal.login, "at": now, "body": body }));
                }
            }
            let target = format!("{}{}", text(&map, "path"), text(&map, "name"));
            let ttl = doc.ttl;
            if self.save_submission(doc.id, seq, map, ttl).await? {
                self.audit(&principal.login, "file.comment", &target, json!({ "submission": id, "thread": thread })).await;
                return self.submission(id).await;
            }
        }
        Err(conflict())
    }

    /// Resolve (or reopen) a thread: its author, the uploader, a reviewer or an
    /// administrator. Resolving the last open thread of a submission that has its
    /// approvals makes it live. Audited.
    pub async fn resolve_thread(&self, id: &str, thread: &str, resolved: bool) -> Result<Value> {
        for _ in 0..MAX_WRITE_RETRIES {
            let (principal, doc, seq, mut map, _) = self.my_submission(id).await?;
            let Some(Value::Array(threads)) = map.get_mut("threads") else { return Err(anyhow::anyhow!("The submission has no threads.")) };
            let found = threads.iter_mut().find(|t| t.get("id").and_then(Value::as_str) == Some(thread)).ok_or_else(|| not_found(format!("No thread '{}'.", thread)))?;
            if found.get("resolved").and_then(Value::as_bool) == Some(resolved) {
                return Ok(view(&doc));
            }
            found["resolved"] = json!(resolved);
            found["resolved_by"] = if resolved { json!(principal.login) } else { Value::Null };
            found["resolved_at"] = if resolved { json!(now_text()) } else { Value::Null };
            let target = format!("{}{}", text(&map, "path"), text(&map, "name"));
            let saved = if text(&map, "status") == "pending" { self.advance(doc.id, seq, map).await? } else { self.save_submission(doc.id, seq, map, doc.ttl).await? };
            if saved {
                let action = if resolved { "file.thread_resolved" } else { "file.thread_reopened" };
                self.audit(&principal.login, action, &target, json!({ "submission": id, "thread": thread })).await;
                return self.submission(id).await;
            }
        }
        Err(conflict())
    }

    /// Undo an approved submission (an administrator or one of its reviewers),
    /// live at once: a new version restores the version before it, or a file it
    /// created goes to the trash. Only while its version is still the file's
    /// current one. Audited.
    pub async fn rollback_submission(&self, id: &str) -> Result<Value> {
        let (principal, doc, seq, mut map, part) = self.my_submission(id).await?;
        if !(part.admin || part.reviewer) {
            return Err(forbidden("Only administrators and the submission's reviewers can roll it back."));
        }
        if text(&map, "status") != "approved" {
            return Err(EngineError::Conflict(format!("The submission is {}; only an approved one can be rolled back.", text(&map, "status"))).into());
        }
        let tess = text(&map, "tessellation").to_string();
        self.files_tessellation(&tess)?;
        let file_id = text(&map, "file_id").to_string();
        let live = map.get("live_version").and_then(Value::as_u64);
        let ulid = Ulid::from_string(&file_id).map_err(|_| not_found("The submission's file is gone."))?;
        let (file, file_seq) = self.read_latest(&DocKey::new(&tess, ulid)).await?;
        let file = file.ok_or_else(|| not_found("The submission's file is gone (deleted or moved to the trash)."))?;
        let current = file.data_json().get("version").and_then(Value::as_u64);
        if current != live {
            return Err(EngineError::Conflict(format!(
                "The file is at version {} now, not the submission's version {}: roll back the later change first, or restore a version.",
                current.unwrap_or(0),
                live.unwrap_or(0)
            ))
            .into());
        }
        map.insert("status".into(), json!("rolled_back"));
        map.insert("rolled_back_by".into(), json!(principal.login));
        map.insert("rolled_back_at".into(), json!(now_text()));
        let target = format!("{}{}", text(&map, "path"), text(&map, "name"));
        match map.get("base_version").and_then(Value::as_u64) {
            Some(base) => {
                self.restore_version_as(&tess, &file_id, base, &Scope::full(), &Scope::full(), &principal.login).await?;
                if !self.save_submission(doc.id, seq, map, None).await? {
                    return Err(conflict());
                }
            }
            None => {
                let record = document(APPROVALS_TESSELLATION, doc.id, map, None);
                let items = vec![
                    BatchItem { key: DocKey::new(&tess, ulid), op: WalOp::Delete { tessellation: tess.clone(), id: ulid }, expected_seq: Some(file_seq) },
                    self.trash_record(&tess, &file, &principal.login),
                    BatchItem { key: DocKey::new(APPROVALS_TESSELLATION, doc.id), op: WalOp::Put(record), expected_seq: Some(seq) },
                ];
                if !files::as_internal(self.commit(items)).await? {
                    return Err(conflict());
                }
            }
        }
        self.audit(&principal.login, "file.rolled_back", &target, json!({ "tessellation": tess, "submission": id, "id": file_id })).await;
        self.submission(id).await
    }

    // -----------------------------------------------------------------------
    // Notifications
    // -----------------------------------------------------------------------

    /// Email the people `event` concerns about `submission` (as the API shows it),
    /// one message each; `by` (who acted) gets none. Best effort: without outbound
    /// email set up nothing is sent, and a failure is logged. The Approvals page
    /// lists submissions either way.
    pub async fn notify_approval(&self, event: ApprovalEvent, submission: &Value, by: &str) {
        if !crate::email::configured(self) {
            return;
        }
        let users = match crate::users::list_users(self).await {
            Ok(users) => users,
            Err(e) => {
                tracing::warn!("⚠️ Approval email not sent: the users couldn't be read: {:#}", e);
                return;
            }
        };
        let email_of = |login: &str| users.iter().find(|u| u.login == login).map(|u| u.email_address.clone()).filter(|e| !e.is_empty());
        let get = |key: &str| submission.get(key).and_then(Value::as_str).unwrap_or_default();
        let uploader = get("uploaded_by");
        let file = format!("{}{}", get("path"), get("name"));
        let tess = get("tessellation");
        let reviewers: Vec<String> = submission.get("reviewers").and_then(Value::as_array).into_iter().flatten().filter_map(|r| r.get("login").and_then(Value::as_str)).map(String::from).collect();
        let notes = || {
            let decisions = submission.get("decisions").and_then(Value::as_array).cloned().unwrap_or_default();
            decisions
                .iter()
                .filter_map(|d| Some(format!("{} ({}): {}", d.get("by")?.as_str()?, d.get("decision")?.as_str()?, d.get("note")?.as_str()?)))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let (logins, subject, text): (Vec<String>, String, String) = match &event {
            ApprovalEvent::Submitted => (
                reviewers.iter().filter(|r| r.as_str() != uploader).cloned().collect(),
                format!("Review needed: {}", file),
                format!(
                    "{} uploaded {} to '{}'. It needs {} approval(s) before it goes live.",
                    uploader,
                    file,
                    tess,
                    submission.get("required").and_then(Value::as_u64).unwrap_or(1)
                ),
            ),
            ApprovalEvent::Approved => (vec![uploader.to_string()], format!("Approved: {}", file), format!("{} in '{}' was approved and is live now.", file, tess)),
            ApprovalEvent::Declined => {
                let notes = notes();
                let notes = if notes.is_empty() { String::new() } else { format!("\n\n{}", notes) };
                (
                    vec![uploader.to_string()],
                    format!("Declined: {}", file),
                    format!("{} declined {} in '{}'. It didn't go live; upload a corrected file to submit it again.{}", by, file, tess, notes),
                )
            }
            ApprovalEvent::RolledBack => (
                vec![uploader.to_string()],
                format!("Rolled back: {}", file),
                format!("{} rolled back your approved upload of {} in '{}'. The version before it is live again (a new file went to the trash).", by, file, tess),
            ),
            ApprovalEvent::Comment { body } => {
                let mut logins: Vec<String> = reviewers.clone();
                logins.push(uploader.to_string());
                for thread in submission.get("threads").and_then(Value::as_array).into_iter().flatten() {
                    logins.extend(thread.get("by").and_then(Value::as_str).map(String::from));
                    logins.extend(thread.get("replies").and_then(Value::as_array).into_iter().flatten().filter_map(|r| r.get("by").and_then(Value::as_str)).map(String::from));
                }
                (logins, format!("New comment: {}", file), format!("{} commented on the submission of {} in '{}':\n\n{}", by, file, tess, body))
            }
        };
        let mut to: Vec<String> = logins.iter().filter(|l| l.as_str() != by).filter_map(|l| email_of(l)).filter(|e| !undeliverable(e)).collect();
        to.sort_unstable_by_key(|e| e.to_ascii_lowercase());
        to.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        if to.is_empty() {
            return;
        }
        // A button straight to the submission, when the lattice knows its public address.
        let label = match &event {
            ApprovalEvent::Submitted => "Review the file",
            ApprovalEvent::Comment { .. } => "Open the discussion",
            _ => "Open in HexDB",
        };
        let link = crate::alerts::ui_link(self, &format!("reviews?id={}", get("id")));
        let (text, html) = approval_message(&self.config.network.lattice_name, &subject, &text, label, link.as_deref());
        for address in to {
            if let Err(e) = crate::email::send_html(self, std::slice::from_ref(&address), &subject, &text, &html).await {
                tracing::warn!("⚠️ Approval email to {} not sent: {:#}", address, e);
            }
        }
    }
}

/// An approval email's text and HTML: the message, then a button to `link` when there
/// is one (in the text, the link itself; without one, where to look).
fn approval_message(lattice: &str, subject: &str, text: &str, label: &str, link: Option<&str>) -> (String, String) {
    use crate::email_layout as layout;
    let paragraphs: String = text.split("\n\n").filter(|p| !p.trim().is_empty()).map(layout::para).collect();
    let first = text.lines().next().unwrap_or_default();
    match link {
        Some(url) => (format!("{}\n\n{}: {}", text, label, url), layout::page(lattice, subject, first, &(paragraphs + &layout::button(label, url)))),
        None => {
            let text = format!("{}\n\nOpen Files, Approvals in the HexDB admin UI.", text);
            let html = layout::from_text(lattice, subject, &text);
            (text, html)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::as_caller, engine::test_engine, users::{NewUser, RoleGrant}};

    async fn user(engine: &HexDBEngine, login: &str) -> Arc<Principal> {
        user_with(engine, login, crate::users::ADMIN_ROLE).await
    }

    async fn user_with(engine: &HexDBEngine, login: &str, role: &str) -> Arc<Principal> {
        let input = NewUser {
            login: login.into(),
            password: "a-long-test-password-1!".into(),
            email_address: format!("{}@example.test", login),
            roles: vec![RoleGrant { name: role.into(), tessellations: vec!["*".into()] }],
            attributes: Default::default(),
            quota_mb: None,
            quota_files: None,
            password_change_required: false,
        };
        let id = crate::users::create_user(engine, input, None).await.expect("user").value.id;
        Arc::new(crate::users::principal_for(engine, &id, "test").await.expect("principal"))
    }

    async fn upload(engine: &HexDBEngine, who: &Arc<Principal>, body: &'static str) -> UploadResult {
        let stream = futures::stream::iter(vec![Ok::<_, std::io::Error>(body.as_bytes())]);
        as_caller(who.clone(), engine.store_file("media", "/a/x.txt", UploadOptions::default(), stream)).await.expect("upload")
    }

    fn sha(body: &str) -> String {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(body.as_bytes()))
    }

    #[test]
    fn approval_emails_link_to_the_submission() {
        let (text, html) = approval_message("lab", "Review needed: /a.txt", "rex uploaded /a.txt.", "Review the file", Some("https://lab.example/ui/reviews?id=01ABC"));
        assert!(text.ends_with("Review the file: https://lab.example/ui/reviews?id=01ABC"), "{}", text);
        assert!(html.contains(r#"href="https://lab.example/ui/reviews?id=01ABC""#) && html.contains(">Review the file</a>"));
        let (text, html) = approval_message("lab", "Review needed: /a.txt", "rex uploaded /a.txt.", "Review the file", None);
        assert!(text.ends_with("Open Files, Approvals in the HexDB admin UI.") && !html.contains("href=\"http"));
    }

    #[test]
    fn reserved_domains_are_never_mailed() {
        for email in ["demo@example.com", "a@reviewers.example", "b@x.test", "c@hexdb.local", "d@foo.invalid", "e@localhost"] {
            assert!(undeliverable(email), "{}", email);
        }
        for email in ["rex@mail.hexdb.dev", "ana@examples.com", "x@test.io"] {
            assert!(!undeliverable(email), "{}", email);
        }
    }

    #[tokio::test]
    async fn uploads_wait_for_approvals_and_resolved_threads_and_roll_back() {
        let (engine, dir) = test_engine().await;
        crate::users::bootstrap(&engine, &engine.config.security).await.expect("roles");
        let (ada, bob, cy) = (user(&engine, "ada").await, user(&engine, "bob").await, user(&engine, "cy").await);
        engine.create_files_tessellation("media").await.unwrap();
        let reviewers = vec!["ADA@example.test".into(), "bob@example.test".into(), "cy@example.test".into()];
        let mut rules = ApprovalRules { default: RuleDefaults { reviewers, required: 2 }, ..Default::default() };
        rules.tessellations.insert("media".into(), TessRule { enabled: true, ..Default::default() });
        engine.set_approval_rules(rules.clone(), "ada").await.unwrap();
        rules.default.reviewers.push("nobody@example.test".into());
        assert!(engine.set_approval_rules(rules, "ada").await.is_err(), "unknown reviewer emails are refused");

        // A new file waits, invisible in its tessellation.
        let first = upload(&engine, &ada, "one").await;
        assert!(first.pending && first.created);
        let sub1 = first.document.id.to_string();
        assert!(as_caller(ada.clone(), engine.file_at_path("media", "/a/x.txt")).await.is_err());

        // The uploader can't approve; a thread holds it back after two approvals.
        assert!(as_caller(ada.clone(), engine.decide_submission(&sub1, true, None)).await.is_err());
        let s = as_caller(bob.clone(), engine.comment_on_submission(&sub1, None, "Is the name right?")).await.unwrap();
        let thread = s["threads"][0]["id"].as_str().unwrap().to_string();
        as_caller(bob.clone(), engine.decide_submission(&sub1, true, None)).await.unwrap();
        let s = as_caller(cy.clone(), engine.decide_submission(&sub1, true, Some("fine"))).await.unwrap();
        assert_eq!(s["status"], "pending");
        assert_eq!(s["approvals"], 2);
        assert!(as_caller(ada.clone(), engine.file_at_path("media", "/a/x.txt")).await.is_err());
        let s = as_caller(ada.clone(), engine.resolve_thread(&sub1, &thread, true)).await.unwrap();
        assert_eq!(s["status"], "approved");
        let doc = as_caller(ada.clone(), engine.file_at_path("media", "/a/x.txt")).await.unwrap();
        assert_eq!(s["file_id"], doc.id.to_string(), "the new file has the ID reserved at submission");
        assert_eq!(crate::slicing::slice_of(APPROVALS_TESSELLATION, first.document.id), crate::slicing::slice_of("media", doc.id), "a submission shares its file's slice");
        let file = doc.data_json();
        assert_eq!((file["version"].as_u64(), file["sha256"].as_str(), file["uploaded_by"].as_str()), (Some(1), Some(sha("one").as_str()), Some("ada")));

        // A new version waits while version 1 stays live; one decline declines it.
        let second = upload(&engine, &ada, "two").await;
        assert!(second.pending && !second.created);
        let content = as_caller(bob.clone(), engine.submission_content(&second.document.id.to_string())).await.unwrap();
        assert_eq!(content.sha256, sha("two"));
        let s = as_caller(bob.clone(), engine.decide_submission(&second.document.id.to_string(), false, Some("wrong file"))).await.unwrap();
        assert_eq!(s["status"], "declined");
        let file = as_caller(ada.clone(), engine.file_at_path("media", "/a/x.txt")).await.unwrap().data_json();
        assert_eq!(file["sha256"], sha("one"));

        // Approved, then rolled back: live at once, as a new version.
        let third = upload(&engine, &ada, "three").await;
        let sub3 = third.document.id.to_string();
        as_caller(bob.clone(), engine.decide_submission(&sub3, true, None)).await.unwrap();
        as_caller(cy.clone(), engine.decide_submission(&sub3, true, None)).await.unwrap();
        let file = as_caller(ada.clone(), engine.file_at_path("media", "/a/x.txt")).await.unwrap().data_json();
        assert_eq!((file["version"].as_u64(), file["sha256"].as_str()), (Some(2), Some(sha("three").as_str())));
        assert!(as_caller(ada.clone(), engine.rollback_submission(&sub1)).await.is_err(), "a later version is live");
        let s = as_caller(cy.clone(), engine.rollback_submission(&sub3)).await.unwrap();
        assert_eq!(s["status"], "rolled_back");
        let file = as_caller(ada.clone(), engine.file_at_path("media", "/a/x.txt")).await.unwrap().data_json();
        assert_eq!((file["version"].as_u64(), file["sha256"].as_str(), file["restored_from"].as_u64()), (Some(3), Some(sha("one").as_str()), Some(1)));

        // Only participants see submissions; turning approvals off leaves pending ones pending.
        let fourth = upload(&engine, &ada, "four").await;
        let dan = user_with(&engine, "dan", "reader").await;
        assert!(as_caller(dan.clone(), engine.submission(&fourth.document.id.to_string())).await.is_err());
        assert_eq!(as_caller(bob.clone(), engine.submissions(None, None, true)).await.unwrap().len(), 1);
        engine.set_approval_rules(ApprovalRules::default(), "ada").await.unwrap();
        assert_eq!(engine.pending_submissions("media").await.unwrap(), 1);
        let fifth = upload(&engine, &ada, "five").await;
        assert!(!fifth.pending, "approvals are off again");
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
}
