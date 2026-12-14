// Upload quotas: how much each user may keep in files tessellations.
//
// A user's usage is what their uploads keep stored: every file (in any files
// tessellation, and in the trash) whose current version they uploaded, with
// that file's earlier versions, in bytes and in files. Limits come from the
// user record (`quota_mb`, `quota_files`; 0 means no limit) or else the
// lattice configuration (`quotas.default_mb`, `quotas.default_files`; 0: no
// limit). Administrators get only an explicit limit of their own.
//
// The check runs when an upload is committed (`commit_file`), so nothing is
// stored past a limit, and before one starts when its size is known (a
// resumable upload's declared size, a PUT's Content-Length). Usage is
// counted from the documents (unrestricted by the user's own row filters:
// what they can't see still takes space) and kept for a minute per user, with
// each committed upload added to it. Counting by user is an index lookup:
// each files tessellation gets an index on `uploaded_by` the first time a
// quota is counted.
//
// Uploads committing at the same time can't share the room left: the commit
// reserves its size (`reserve_quota`) between the check and the commit, and
// checks count what other uploads have reserved.
//
// A files tessellation can have limits of its own too (`quota` in its catalog
// entry, set with PUT /tessellations/{name}/quota): everything it holds, its
// earlier versions and trashed files included, whoever uploaded them.

use crate::catalog::TessQuota;
use crate::engine::{DocumentQuery, EngineError, HexDBEngine};
use crate::index::IndexDef;
use crate::filter::Filter;
use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CACHE_FOR: Duration = Duration::from_secs(60);

const FILE_LIMIT_HELP: &str = "Files in the trash still count. Permanently delete unwanted files from the trash or ask an administrator to raise the limit.";
const BYTE_LIMIT_HELP: &str = "Earlier versions and files in the trash still count. Remove unwanted versions, permanently delete unwanted files from the trash, or ask an administrator to raise the limit.";

/// What a user's uploads keep stored.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq)]
pub struct QuotaUsage {
    pub bytes: u64,
    pub files: u64,
}

/// The cache key of a tessellation's usage (users' logins can't start with a NUL).
fn tess_key(tess: &str) -> String {
    format!("\u{0}tess:{}", tess)
}

/// Usage per user (and per tessellation), counted recently, and what uploads
/// being committed have reserved.
#[derive(Default)]
pub struct QuotaCache {
    usage: Mutex<HashMap<String, (Instant, QuotaUsage)>>,
    reserved: Mutex<HashMap<String, QuotaUsage>>,
    /// Held from a commit's check until its reservation is made, so two
    /// commits can't both see the same room.
    gate: tokio::sync::Mutex<()>,
    /// Commits added to the counted usage so far: a recount during which one
    /// landed may have missed it, so it isn't kept (the next check counts again).
    added: std::sync::atomic::AtomicU64,
}

impl QuotaCache {
    fn reserved(&self, key: &str) -> QuotaUsage {
        self.reserved.lock().unwrap().get(key).copied().unwrap_or_default()
    }
}

/// Room an upload holds in its user's and tessellation's quotas until it
/// commits (when the committed usage is counted instead) or fails.
pub(crate) struct QuotaReservation<'a> {
    cache: &'a QuotaCache,
    keys: [String; 2],
    usage: QuotaUsage,
}

impl Drop for QuotaReservation<'_> {
    fn drop(&mut self) {
        let mut reserved = self.cache.reserved.lock().unwrap();
        for key in &self.keys {
            if let Some(held) = reserved.get_mut(key) {
                held.bytes = held.bytes.saturating_sub(self.usage.bytes);
                held.files = held.files.saturating_sub(self.usage.files);
                if *held == QuotaUsage::default() {
                    reserved.remove(key);
                }
            }
        }
    }
}

/// A user's limits; none: no limit.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct QuotaLimits {
    pub bytes: Option<u64>,
    pub files: Option<u64>,
}

fn limit(value: Option<u64>) -> Option<u64> {
    value.filter(|v| *v > 0)
}

impl HexDBEngine {
    /// The limits that apply to `login`.
    pub async fn quota_limits(&self, login: &str) -> Result<QuotaLimits> {
        let user = crate::users::find_for_login(self, login).await?.map(|(_, u)| u);
        let admin = user.as_ref().is_some_and(|u| u.roles.iter().any(|r| r.name == crate::users::ADMIN_ROLE));
        let default = |key: &str| if admin { None } else { self.config_value(key).as_u64() };
        let mb = user.as_ref().and_then(|u| u.quota_mb).or_else(|| default("quotas.default_mb"));
        let files = user.as_ref().and_then(|u| u.quota_files).or_else(|| default("quotas.default_files"));
        Ok(QuotaLimits { bytes: limit(mb).map(|m| m.saturating_mul(1024 * 1024)), files: limit(files) })
    }

    /// What `login`'s uploads keep stored (counted at most a minute ago).
    pub async fn quota_usage(&self, login: &str) -> Result<QuotaUsage> {
        if let Some((at, usage)) = self.quota_cache.usage.lock().unwrap().get(login) {
            if at.elapsed() < CACHE_FOR {
                return Ok(*usage);
            }
        }
        let added = self.quota_cache.added.load(std::sync::atomic::Ordering::Acquire);
        let mut usage = QuotaUsage::default();
        let filter = Filter::parse(&json!({ "uploaded_by": login }))?;
        let names: Vec<String> = self.tessellation_details().into_iter().map(|(name, _)| name).filter(|name| self.holds_files(name) && name != crate::files::APPROVALS_TESSELLATION).collect();
        for tess in names {
            // An index makes counting one user's files a lookup, not a scan.
            if self.is_writable() {
                let index = IndexDef { fields: vec!["uploaded_by".into()], ..Default::default() };
                if let Err(e) = self.ensure_internal_index(&tess, index).await {
                    tracing::debug!("No uploaded_by index on '{}': {:#}", tess, e);
                }
            }
            // Resume in ID order. Increasing offsets would re-read and re-filter
            // every earlier page of this user's files on a cold recount.
            let mut after = None;
            loop {
                let query = DocumentQuery { filter: filter.clone(), sort: vec![], offset: 0, limit: 1000, after, with_total: false };
                let page = self.query_documents_inner(&tess, &query).await?;
                for doc in &page.documents {
                    let data = doc.data_json();
                    let earlier: u64 = data["versions"].as_array().into_iter().flatten().filter_map(|v| v["size"].as_u64()).sum();
                    usage.bytes += data["size"].as_u64().unwrap_or(0) + earlier;
                    usage.files += 1;
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        self.keep_count(login.to_string(), usage, added);
        Ok(usage)
    }

    /// `check_quota`, then hold the room until the returned reservation is
    /// dropped: after the commit has added the upload to the counted usage
    /// (`quota_add`), or when it fails.
    pub(crate) async fn reserve_quota(&self, login: &str, tess: &str, bytes: u64, new_file: bool) -> Result<QuotaReservation<'_>> {
        let _gate = self.quota_cache.gate.lock().await;
        self.check_quota(login, tess, bytes, new_file).await?;
        let usage = QuotaUsage { bytes, files: u64::from(new_file) };
        let keys = [login.to_string(), tess_key(tess)];
        let mut reserved = self.quota_cache.reserved.lock().unwrap();
        for key in &keys {
            let held = reserved.entry(key.clone()).or_default();
            held.bytes += usage.bytes;
            held.files += usage.files;
        }
        Ok(QuotaReservation { cache: &self.quota_cache, keys, usage })
    }

    /// Refuse an upload to `tess` of `bytes` (a new file when `new_file`) that
    /// would take `login`, or the tessellation, past a limit, counting what
    /// other uploads being committed have reserved.
    pub async fn check_quota(&self, login: &str, tess: &str, bytes: u64, new_file: bool) -> Result<()> {
        self.check_quota_with(login, tess, bytes, new_file, QuotaUsage::default()).await
    }

    /// [`check_quota`](Self::check_quota), counting `pending` too: the uploader's
    /// uploads waiting for approval, which a new submission is checked with (so
    /// pending uploads can't pile up past the quota) but which aren't charged yet.
    pub(crate) async fn check_quota_with(&self, login: &str, tess: &str, bytes: u64, new_file: bool, pending: QuotaUsage) -> Result<()> {
        self.check_tessellation_quota(tess, bytes, new_file).await?;
        // HexDB's own work (replication, restores by the system) has no user quota.
        if login.is_empty() || login == "system" {
            return Ok(());
        }
        let limits = self.quota_limits(login).await?;
        if limits.bytes.is_none() && limits.files.is_none() {
            return Ok(());
        }
        // Reserved first, counted second (see check_tessellation_quota).
        let reserved = self.quota_cache.reserved(login);
        let counted = self.quota_usage(login).await?;
        let usage = QuotaUsage { bytes: counted.bytes + reserved.bytes + pending.bytes, files: counted.files + reserved.files + pending.files };
        if let Some(max) = limits.bytes.filter(|max| usage.bytes.saturating_add(bytes) > *max) {
            return Err(EngineError::QuotaExceeded(format!(
                "This upload would exceed your {} MB quota ({} MB used). {BYTE_LIMIT_HELP}",
                max / (1024 * 1024),
                usage.bytes / (1024 * 1024)
            ))
            .into());
        }
        if let Some(max) = limits.files.filter(|max| new_file && usage.files >= *max) {
            return Err(EngineError::QuotaExceeded(format!("You reached your file limit ({max}). {FILE_LIMIT_HELP}")).into());
        }
        Ok(())
    }

    /// Cache a recount, unless a commit was added while it ran (`added` is the
    /// count of commits when it started): it may have missed that one.
    fn keep_count(&self, key: String, usage: QuotaUsage, added: u64) {
        let mut cache = self.quota_cache.usage.lock().unwrap();
        if self.quota_cache.added.load(std::sync::atomic::Ordering::Acquire) == added {
            cache.insert(key, (Instant::now(), usage));
        }
    }

    /// Add a committed upload to `login`'s and `tess`'s counted usage.
    pub(crate) fn quota_add(&self, login: &str, tess: &str, bytes: u64, new_file: bool) {
        let mut cache = self.quota_cache.usage.lock().unwrap();
        self.quota_cache.added.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        for key in [login.to_string(), tess_key(tess)] {
            if let Some((_, usage)) = cache.get_mut(&key) {
                usage.bytes += bytes;
                usage.files += u64::from(new_file);
            }
        }
    }

    /// A files tessellation's limits, if it has any.
    pub fn tessellation_quota(&self, tess: &str) -> Option<TessQuota> {
        self.tessellation_info(tess).and_then(|i| i.quota).filter(|q| q.mb.is_some_and(|m| m > 0) || q.files.is_some_and(|f| f > 0))
    }

    /// Set (or with None, remove) a files tessellation's limits.
    pub fn set_tessellation_quota(&self, tess: &str, quota: Option<TessQuota>) -> Result<()> {
        self.ensure_writable()?;
        if !self.tessellation_info(tess).is_some_and(|i| i.is_files()) {
            return Err(EngineError::Invalid(format!("'{}' isn't a files tessellation; only files tessellations have quotas.", tess)).into());
        }
        self.set_quota_unchecked(tess, quota.filter(|q| q.mb.is_some() || q.files.is_some()))?;
        self.quota_cache.usage.lock().unwrap().remove(&tess_key(tess));
        Ok(())
    }

    /// Replace a tessellation's limits with the Overseer's (replication).
    pub(crate) fn set_quota_unchecked(&self, tess: &str, quota: Option<TessQuota>) -> Result<()> {
        let mut catalog = self.catalog.lock().unwrap();
        if let Some(info) = catalog.tessellations.get_mut(tess) {
            if info.quota != quota {
                info.quota = quota;
                self.save_catalog(&catalog)?;
            }
        }
        Ok(())
    }

    /// Everything a files tessellation holds: its files with their earlier
    /// versions, and its trashed files (counted at most a minute ago).
    pub async fn tessellation_usage(&self, tess: &str) -> Result<QuotaUsage> {
        let key = tess_key(tess);
        if let Some((at, usage)) = self.quota_cache.usage.lock().unwrap().get(&key) {
            if at.elapsed() < CACHE_FOR {
                return Ok(*usage);
            }
        }
        let added = self.quota_cache.added.load(std::sync::atomic::Ordering::Acquire);
        let mut usage = QuotaUsage::default();
        let mut add = |data: &Value| {
            let earlier: u64 = data["versions"].as_array().into_iter().flatten().filter_map(|v| v["size"].as_u64()).sum();
            usage.bytes += data["size"].as_u64().unwrap_or(0) + earlier;
            usage.files += 1;
        };
        let mut after = None;
        loop {
            let page = self.list_documents(tess, after, 1000).await?;
            page.documents.iter().for_each(|d| add(&d.data_json()));
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        if self.tessellation_exists(crate::files::TRASH_TESSELLATION) {
            for doc in self.matching_documents(crate::files::TRASH_TESSELLATION, &Filter::parse(&json!({ "from": tess }))?).await? {
                add(&doc.data_json());
            }
        }
        self.keep_count(key, usage, added);
        Ok(usage)
    }

    async fn check_tessellation_quota(&self, tess: &str, bytes: u64, new_file: bool) -> Result<()> {
        let Some(quota) = self.tessellation_quota(tess) else { return Ok(()) };
        // Reserved first, counted second: a commit adds itself to the counted usage before it
        // releases its reservation, so in this order it's seen at least once (read the other
        // way round, one finishing in between would be in neither).
        let reserved = self.quota_cache.reserved(&tess_key(tess));
        let counted = self.tessellation_usage(tess).await?;
        let usage = QuotaUsage { bytes: counted.bytes + reserved.bytes, files: counted.files + reserved.files };
        if let Some(mb) = quota.mb.filter(|m| *m > 0) {
            if usage.bytes.saturating_add(bytes) > mb.saturating_mul(1024 * 1024) {
                return Err(EngineError::QuotaExceeded(format!(
                    "This upload would exceed the {} MB quota for '{tess}' ({} MB used). {BYTE_LIMIT_HELP}",
                    mb,
                    usage.bytes / (1024 * 1024)
                ))
                .into());
            }
        }
        if let Some(max) = quota.files.filter(|f| *f > 0 && new_file && usage.files >= *f) {
            return Err(EngineError::QuotaExceeded(format!("'{tess}' reached its file limit ({max}). {FILE_LIMIT_HELP}")).into());
        }
        Ok(())
    }

    /// Invalidate the cache after a delete or purge. Trashed files still count until purged.
    pub(crate) fn quota_forget(&self) {
        self.quota_cache.usage.lock().unwrap().clear();
    }

    /// `login`'s limits and usage, for display.
    pub async fn quota_view(&self, login: &str) -> Result<Value> {
        let limits = self.quota_limits(login).await?;
        let usage = if limits.bytes.is_some() || limits.files.is_some() { self.quota_usage(login).await? } else { QuotaUsage::default() };
        Ok(json!({ "limit_bytes": limits.bytes, "limit_files": limits.files, "used_bytes": usage.bytes, "used_files": usage.files }))
    }
}

#[cfg(test)]
mod tests {
    use super::QuotaUsage;
    use crate::engine::{test_engine, writes::BatchItem};
    use crate::{hex::DocKey, wal::WalOp};
    use serde_json::json;
    use ulid::Ulid;

    #[tokio::test]
    async fn quota_recount_crosses_a_full_page_and_counts_earlier_versions() {
        let (engine, dir) = test_engine().await;
        engine.create_files_tessellation("media").await.unwrap();

        // Seed metadata in batches so the test exercises the cold count,
        // independent of the upload path's incremental usage cache.
        let mut items = Vec::new();
        for i in 0..1002 {
            let id = Ulid::generate();
            let owner = if i == 500 { "other" } else { "ada" };
            let data = json!({
                "path": "/", "name": format!("{i}.bin"), "uploaded_by": owner,
                "size": 7, "versions": [{ "size": 3 }]
            });
            let doc = super::super::document("media", id, data.as_object().unwrap().clone(), None);
            items.push(BatchItem { key: DocKey::new("media", id), op: WalOp::Put(doc), expected_seq: Some(0) });
            if items.len() == 250 || i == 1001 {
                let batch = std::mem::take(&mut items);
                assert!(crate::files::as_internal(engine.commit(batch)).await.unwrap());
            }
        }

        assert_eq!(engine.quota_usage("ada").await.unwrap(), QuotaUsage { bytes: 10_010, files: 1001 });
        assert_eq!(engine.quota_usage("other").await.unwrap(), QuotaUsage { bytes: 10, files: 1 });
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
}
