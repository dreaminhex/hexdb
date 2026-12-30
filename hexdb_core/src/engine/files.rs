// HexDB Core Engine: binary files
//
// Uploads, downloads, the trash, versions, and garbage collection for files
// tessellations (see `crate::files` for the document shape and
// `crate::blobs` for the chunk store).
//
// An upload streams the body through the chunker into the chunk store, writes
// a manifest chunk, makes the chunks durable, and only then commits the file's
// document. A crash before the commit leaves unreferenced chunks, which the
// next garbage collection removes. Uploading to a path that already has a file
// makes a new version of it; the previous one is kept in `versions`.
//
// Document writes through the generic routes go through `guard_file_writes`:
// system fields keep their stored values, new documents can't be created
// (files are uploaded), and a delete moves the document to the trash.

use super::{writes::BatchItem, EngineError, HexDBEngine, MAX_WRITE_RETRIES};
use crate::{
    auth::Action,
    blobs::{self, ChunkId, Pins, ScrubReport, SweepReport},
    catalog::TessellationInfo,
    document::{infer_fields_from_json, Document},
    files::{self, Chunker, Manifest, FILES_KIND, PATH_INDEX, SYSTEM_FIELDS, TRASH_FIELDS, TRASH_TESSELLATION, UPLOADS_TESSELLATION},
    filter::Filter,
    hex::DocKey,
    index::{IndexDef, IndexKind},
    wal::WalOp,
};
use anyhow::{anyhow, Result};
use crate::clock::UtcTime;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::Arc, sync::atomic::Ordering, time::Duration};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use ulid::Ulid;

pub(crate) mod ai_files;
pub(crate) mod approvals;
pub(crate) mod content;
pub(crate) mod quotas;

/// What the client says about an upload.
#[derive(Debug, Clone, Default)]
pub struct UploadOptions {
    /// The declared content type (used when sniffing finds nothing better).
    pub content_type: Option<String>,
    pub created_at: Option<UtcTime>,
    pub modified_at: Option<UtcTime>,
}

#[derive(Debug, Clone)]
pub struct UploadResult {
    pub document: Document,
    /// True for a new file, false for a new version of an existing one.
    pub created: bool,
    /// True if the content was identical to the current version (nothing stored).
    pub unchanged: bool,
    /// True if the upload waits for approval: `document` is its submission
    /// (in `_approvals`), and the file is unchanged until it's approved.
    pub pending: bool,
}

/// A file's content, stored and ready to commit.
struct Staged {
    manifest: Manifest,
    size: u64,
    sha256: String,
    content_type: String,
    compressed: bool,
}

/// One version of a file's content, ready to read.
#[derive(Debug, Clone)]
pub struct FileContent {
    pub id: Ulid,
    pub name: String,
    pub content_type: String,
    pub size: u64,
    pub sha256: String,
    pub version: u64,
    pub modified_at: Option<String>,
    pub manifest: Manifest,
}

/// Files waiting for metadata extraction: (tessellation, ID, force).
pub struct ExtractQueue {
    tx: mpsc::UnboundedSender<(String, Ulid, bool)>,
    rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<(String, Ulid, bool)>>>,
}

impl Default for ExtractQueue {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        ExtractQueue { tx, rx: std::sync::Mutex::new(Some(rx)) }
    }
}

/// Manifests to fetch from other hexes and counters for the copies.
pub struct FileSync {
    tx: mpsc::UnboundedSender<SyncItem>,
    rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<SyncItem>>>,
    scan: tokio::sync::Notify,
    pub(crate) fetched: std::sync::atomic::AtomicU64,
    pub(crate) failed: std::sync::atomic::AtomicU64,
    /// How far this replica holds the content of the files it applied (see `content`).
    pub(crate) content: content::ContentProgress,
}

/// Something to copy from another hex if it's missing here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SyncItem {
    /// A file's content: its manifest and every chunk the manifest lists.
    Content(ChunkId),
    /// A thumbnail: one chunk.
    Thumbnail(ChunkId),
}

impl Default for FileSync {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        FileSync {
            tx,
            rx: std::sync::Mutex::new(Some(rx)),
            scan: tokio::sync::Notify::new(),
            fetched: Default::default(),
            failed: Default::default(),
            content: Default::default(),
        }
    }
}

/// Aad that binds a sealed chunk to its ID.
const CONTENT_KEY_AAD: &[u8] = b"HexDB content key";

/// A file's content read from the chunk store, for extraction.
struct BlobSource {
    store: Arc<blobs::BlobStore>,
    /// (chunk, offset of its first byte, length)
    chunks: Vec<(ChunkId, u64, u32)>,
    size: u64,
    current: Option<(usize, Arc<Vec<u8>>)>,
    /// Set when content couldn't be read: what was extracted then says nothing about the file.
    unreadable: Arc<std::sync::atomic::AtomicBool>,
}

impl BlobSource {
    fn new(store: Arc<blobs::BlobStore>, manifest: &Manifest) -> BlobSource {
        let mut offset = 0;
        let chunks = manifest
            .chunks
            .iter()
            .map(|(id, len)| {
                let entry = (*id, offset, *len);
                offset += *len as u64;
                entry
            })
            .collect();
        BlobSource { store, chunks, size: offset, current: None, unreadable: Default::default() }
    }

    /// Report content that couldn't be read in `unreadable`.
    fn reporting(self, unreadable: &Arc<std::sync::atomic::AtomicBool>) -> BlobSource {
        BlobSource { unreadable: unreadable.clone(), ..self }
    }
}

impl crate::extract::ByteSource for BlobSource {
    fn len(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        if offset >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let index = self.chunks.partition_point(|(_, start, _)| *start <= offset) - 1;
        let data = match &self.current {
            Some((i, data)) if *i == index => data.clone(),
            _ => {
                let data = self.store.get(&self.chunks[index].0).map_err(|e| {
                    self.unreadable.store(true, std::sync::atomic::Ordering::Relaxed);
                    std::io::Error::other(format!("{:#}", e))
                })?;
                self.current = Some((index, data.clone()));
                data
            }
        };
        let within = (offset - self.chunks[index].1) as usize;
        let n = buf.len().min(data.len() - within);
        buf[..n].copy_from_slice(&data[within..within + n]);
        Ok(n)
    }
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    EngineError::Invalid(message.into()).into()
}

fn not_found(message: impl Into<String>) -> anyhow::Error {
    EngineError::NotFound(message.into()).into()
}

fn now_text() -> String {
    crate::clock::rfc3339_millis(jiff::Timestamp::now())
}

fn time_text(at: UtcTime) -> String {
    crate::clock::rfc3339_millis(at.0)
}

fn caller_login() -> String {
    crate::access::caller().map(|p| p.login.clone()).unwrap_or_else(|| "system".into())
}

fn as_map(doc: &Document) -> Map<String, Value> {
    match doc.data_json() {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn document(tess: &str, id: Ulid, map: Map<String, Value>, ttl: Option<i64>) -> Document {
    Document { id, tessellation: tess.to_string(), data: infer_fields_from_json(&Value::Object(map)), ttl }
}

/// The manifest chunks a stored file document references.
pub(crate) fn manifests_of_doc(doc: &Document) -> Vec<ChunkId> {
    manifests_of(&as_map(doc))
}

/// What [`HexDBEngine::repair_thumbnails`] did about thumbnails the Overseer doesn't have.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ThumbnailRepair {
    /// Copied from another hex.
    pub copied: usize,
    /// Queued to be made again from the file (extraction is on).
    pub queued: usize,
    /// Dropped from their files, which wait for extraction again.
    pub dropped: usize,
    /// Still missing: extraction is off, or a hex that may have them can't be asked.
    pub missing: usize,
}

/// The chunk holding a file document's thumbnail, if it has one.
pub(crate) fn thumbnail_of_doc(doc: &Document) -> Option<ChunkId> {
    thumbnail_of(&as_map(doc))
}

fn thumbnail_of(map: &Map<String, Value>) -> Option<ChunkId> {
    map.get("thumbnail")?.get("chunk")?.as_str().and_then(blobs::parse_chunk_id)
}

/// The manifest chunks a file document references (current and earlier versions).
fn manifests_of(map: &Map<String, Value>) -> Vec<ChunkId> {
    let current = map.get("content");
    let earlier = map.get("versions").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.get("content"));
    current
        .into_iter()
        .chain(earlier)
        .filter_map(|c| c.get("manifest").and_then(Value::as_str).and_then(blobs::parse_chunk_id))
        .collect()
}

/// The fields describing one version's content, for `versions`.
fn version_entry(map: &Map<String, Value>) -> Value {
    let mut entry = Map::new();
    for key in ["version", "size", "content_type", "sha256", "content", "scan", "modified_at", "uploaded_at", "uploaded_by"] {
        if let Some(value) = map.get(key) {
            entry.insert(key.into(), value.clone());
        }
    }
    Value::Object(entry)
}

impl HexDBEngine {
    /// The chunk store.
    pub fn blobs(&self) -> &Arc<blobs::BlobStore> {
        &self.blobs
    }

    /// Fail unless `tess` is a files tessellation.
    pub fn files_tessellation(&self, tess: &str) -> Result<TessellationInfo> {
        match self.tessellation_info(tess) {
            Some(info) if info.is_files() => Ok(info),
            Some(_) => Err(invalid(format!("'{}' isn't a files tessellation. Create one with {{\"name\": ..., \"kind\": \"files\"}}.", tess))),
            None => Err(not_found(format!("Tessellation '{}' not found.", tess))),
        }
    }

    /// Create a files tessellation with its (path, name) index. False if it already exists.
    pub async fn create_files_tessellation(&self, name: &str) -> Result<bool> {
        self.ensure_writable()?;
        if let Some(info) = self.tessellation_info(name) {
            if !info.is_files() {
                return Err(EngineError::Conflict(format!("Tessellation '{}' already exists and holds documents, not files.", name)).into());
            }
            return Ok(false);
        }
        self.create_tessellation_unchecked(name, FILES_KIND)?;
        self.ensure_file_indexes(name).await?;
        Ok(true)
    }

    /// Create the indexes every files tessellation has, if missing.
    pub(crate) async fn ensure_file_indexes(&self, name: &str) -> Result<()> {
        let info = self.files_tessellation(name)?;
        if !info.indexes.iter().any(|i| i.name == PATH_INDEX) {
            let def = IndexDef { name: PATH_INDEX.into(), kind: IndexKind::Field, fields: vec!["path".into(), "name".into()], unique: true, analyzer: None, ..Default::default() };
            self.create_index_unchecked(name, def).await?;
        }
        // Every string in a file's name, folders, tags, description and
        // extracted metadata is searchable with $text.
        let fields = ["name", "path", "tags", "description", "meta", "ai"].map(String::from).to_vec();
        // Before 1.6 the search index didn't cover `ai` (AI tags and descriptions).
        let old = ["name", "path", "tags", "description", "meta"].map(String::from).to_vec();
        if let Some(existing) = info.indexes.iter().find(|i| i.name == files::SEARCH_INDEX && i.kind == IndexKind::Text && i.fields == old) {
            info!("🔎 Adding AI tags to the search index of '{}'.", name);
            self.drop_index_unchecked(name, &existing.name)?;
            let def = IndexDef { name: files::SEARCH_INDEX.into(), kind: IndexKind::Text, fields: fields.clone(), unique: false, analyzer: existing.analyzer.clone(), ..Default::default() };
            self.create_index_unchecked(name, def).await?;
        } else if !info.indexes.iter().any(|i| i.kind == IndexKind::Text) {
            let def = IndexDef { name: files::SEARCH_INDEX.into(), kind: IndexKind::Text, fields, unique: false, analyzer: None, ..Default::default() };
            self.create_index_unchecked(name, def).await?;
        }
        Ok(())
    }

    /// The live file at a path, with its version.
    async fn find_file(&self, tess: &str, path: &str, name: &str) -> Result<Option<(Document, u64)>> {
        let filter = Filter::parse(&json!({ "path": path, "name": name }))?;
        let Some(doc) = self.matching_documents(tess, &filter).await?.into_iter().next() else { return Ok(None) };
        let (doc, seq) = self.read_latest(&DocKey::new(tess, doc.id)).await?;
        Ok(doc.map(|d| (d, seq)))
    }

    /// Store a file at `file_path` (`folder/name`) in a files tessellation,
    /// streaming its content from `body`. A file already at that path gets a
    /// new version.
    pub async fn store_file<S, B, E>(&self, tess: &str, file_path: &str, options: UploadOptions, mut body: S) -> Result<UploadResult>
    where
        S: Stream<Item = std::result::Result<B, E>> + Unpin,
        B: AsRef<[u8]>,
        E: std::fmt::Display,
    {
        self.files_tessellation(tess)?;
        self.ensure_uploads()?;
        self.ensure_writable()?;
        let (path, name) = files::split_file_path(file_path)?;
        self.check_file_space(0)?;
        let max = self.config.files.max_file_mb.saturating_mul(1024 * 1024);

        let mut pins = Pins::new(self.blobs.clone());
        let mut chunker = Chunker::default();
        let mut sha = Sha256::new();
        let mut size = 0u64;
        let mut head = Vec::new();
        let mut manifest = Manifest::default();
        let mut content_type: Option<String> = None;
        let mut compressed = false;
        loop {
            let (ready, done) = match body.next().await {
                Some(Ok(bytes)) => {
                    let bytes = bytes.as_ref();
                    size += bytes.len() as u64;
                    if max > 0 && size > max {
                        return Err(EngineError::TooLarge(format!(
                            "The file is larger than {} MB (files.max_file_mb).",
                            self.config.files.max_file_mb
                        ))
                        .into());
                    }
                    sha.update(bytes);
                    if head.len() < 8192 {
                        head.extend_from_slice(&bytes[..bytes.len().min(8192 - head.len())]);
                    }
                    (chunker.push(bytes), false)
                }
                Some(Err(e)) => return Err(invalid(format!("The upload was interrupted: {}", e))),
                None => (std::mem::take(&mut chunker).finish(), true),
            };
            if !ready.is_empty() {
                // The first chunk is ready only with enough of the file to sniff.
                let kind = content_type.get_or_insert_with(|| files::sniff_type(&head, &name, options.content_type.as_deref()));
                let compress = files::should_compress(kind);
                for chunk in ready {
                    let len = chunk.len() as u32;
                    let (back, stored) = self.put_chunk(pins, chunk, compress).await?;
                    pins = back;
                    compressed |= compress;
                    manifest.chunks.push((stored.id, len));
                }
            }
            if done {
                break;
            }
        }
        let content_type = content_type.unwrap_or_else(|| files::sniff_type(&head, &name, options.content_type.as_deref()));
        let staged = Staged { manifest, size, sha256: hex::encode(sha.finalize()), content_type, compressed };
        self.commit_file(tess, &path, &name, &options, staged, pins, None, None).await
    }

    /// Store a file's manifest and make its chunks durable, scan the file, then
    /// create the file at `path` + `name`, or add a version to the file already there.
    /// `scanned`: the scan record of a file already scanned (a quarantined file released).
    /// With approvals on for `tess`, the file waits as a submission instead (see
    /// `approvals`); `approving` is set when an approved submission goes live, and its
    /// record commits in the same batch as the file.
    #[allow(clippy::too_many_arguments)]
    async fn commit_file(
        &self,
        tess: &str,
        path: &str,
        name: &str,
        options: &UploadOptions,
        staged: Staged,
        pins: Pins,
        scanned: Option<Value>,
        approving: Option<approvals::Approving>,
    ) -> Result<UploadResult> {
        let Staged { manifest, size, sha256, content_type, compressed } = staged;
        let (pins, stored) = self.put_chunk(pins, manifest.encode(), true).await?;
        let store = self.blobs.clone();
        tokio::task::spawn_blocking(move || store.sync()).await.map_err(|e| anyhow!("{}", e))??;
        let content = json!({ "manifest": blobs::chunk_hex(&stored.id), "chunks": manifest.chunks.len(), "compressed": compressed });

        // Scanned before anything commits: an infected file never becomes a document
        // in its tessellation, so it never reaches another hex. A scanner that can't
        // answer holds the upload (nothing is stored but chunks GC removes).
        let scan = match (scanned, self.active_scanner()) {
            (Some(scanned), _) => Some(scanned),
            (None, Some(scanner)) => {
                let report = self.scan_content(&scanner, &manifest, size).await?;
                if report.is_infected() {
                    let quarantined = Quarantined { tess, path, name, size, sha256: &sha256, content_type: &content_type, content: &content, report: &report };
                    let error = self.quarantine(quarantined).await;
                    drop(pins);
                    return Err(error);
                }
                Some(json!(report))
            }
            (None, None) => None,
        };

        let (read, write) = (self.caller_scope(tess, Action::Read), self.caller_scope(tess, Action::Upload));
        let login = caller_login();
        if approving.is_none() {
            if let Some(rule) = self.approval_rule(tess).await? {
                let submission = approvals::NewSubmission { tess, path, name, options, size, sha256: &sha256, content_type: &content_type, content: &content, scan: scan.as_ref() };
                let result = self.submit_file(rule, submission, &read, &write).await;
                drop(pins);
                return result;
            }
        }
        // Quotas (a new version counts its size; a new file counts one file too).
        let existing = self.find_file(tess, path, name).await?.is_some();
        let reservation = self.reserve_quota(&login, tess, size, !existing).await?;
        for _ in 0..MAX_WRITE_RETRIES {
            let now = now_text();
            let modified = options.modified_at.map(time_text).unwrap_or_else(|| now.clone());
            let (doc, expected, created) = match self.find_file(tess, path, name).await? {
                Some((previous, seq)) => {
                    if !write.allows(&previous) {
                        return Err(EngineError::Conflict(format!(
                            "A file named '{}' exists in {} outside what your role may change.",
                            name, path
                        ))
                        .into());
                    }
                    let mut map = as_map(&previous);
                    if map.get("sha256").and_then(Value::as_str) == Some(sha256.as_str()) && map.get("size").and_then(Value::as_u64) == Some(size) {
                        if let Some(approving) = &approving {
                            // Approved content that's already current: only the record changes.
                            let version = map.get("version").and_then(Value::as_u64).unwrap_or(1);
                            if !self.commit(vec![approving.record(previous.id, version)]).await? {
                                return Err(EngineError::Conflict("The submission changed meanwhile; try again.".into()).into());
                            }
                        }
                        return Ok(UploadResult { document: read.mask(previous), created: false, unchanged: true, pending: false });
                    }
                    let version = map.get("version").and_then(Value::as_u64).unwrap_or(1) + 1;
                    let mut versions = vec![version_entry(&map)];
                    versions.extend(map.get("versions").and_then(Value::as_array).cloned().unwrap_or_default());
                    map.insert("versions".into(), Value::Array(self.trim_versions(versions)));
                    map.insert("version".into(), json!(version));
                    map.insert("size".into(), json!(size));
                    map.insert("content_type".into(), json!(content_type));
                    map.insert("sha256".into(), json!(sha256));
                    map.insert("content".into(), content.clone());
                    match &scan {
                        Some(scan) => map.insert("scan".into(), scan.clone()),
                        None => map.remove("scan"),
                    };
                    map.insert("modified_at".into(), json!(modified));
                    map.insert("uploaded_at".into(), json!(now));
                    map.insert("uploaded_by".into(), json!(login));
                    map.remove("meta");
                    map.remove("thumbnail");
                    map.remove("ai");
                    map.insert("extract".into(), json!({ "status": "pending" }));
                    (document(tess, previous.id, map, previous.ttl), seq, false)
                }
                None => {
                    let created_at = options.created_at.map(time_text).unwrap_or_else(|| modified.clone());
                    let map = json!({
                        "name": name, "path": path, "size": size, "content_type": content_type, "sha256": sha256,
                        "content": content, "version": 1, "versions": [],
                        "created_at": created_at, "modified_at": modified, "uploaded_at": now, "uploaded_by": login,
                        "extract": { "status": "pending" },
                    });
                    let Value::Object(mut map) = map else { unreachable!() };
                    if let Some(scan) = &scan {
                        map.insert("scan".into(), scan.clone());
                    }
                    let id = approving.as_ref().and_then(approvals::Approving::new_file_id).unwrap_or_else(|| self.new_document_id(tess));
                    (document(tess, id, map, None), 0, true)
                }
            };
            if !write.allows(&doc) {
                return Err(EngineError::Forbidden(format!("Your role may not store this file in '{}'.", tess)).into());
            }
            let version = doc.data_json().get("version").and_then(Value::as_u64).unwrap_or(1);
            let mut items = vec![BatchItem { key: DocKey::new(tess, doc.id), op: WalOp::Put(doc), expected_seq: Some(expected) }];
            self.run_before_triggers(&mut items).await?;
            if let Some(approving) = &approving {
                items.push(approving.record(items[0].key.id, version));
            }
            let stored_doc = match &items[0].op {
                WalOp::Put(d) => d.clone(),
                _ => unreachable!(),
            };
            match files::as_internal(self.commit(items)).await {
                Ok(true) => {
                    drop(pins);
                    self.queue_extraction(tess, stored_doc.id, false);
                    self.quota_add(&login, tess, size, created);
                    drop(reservation);
                return Ok(UploadResult { document: read.mask(stored_doc), created, unchanged: false, pending: false });
                }
                Ok(false) => continue,
                // Another upload created the same path first: become a new version of it.
                Err(e) if created && matches!(e.downcast_ref::<EngineError>(), Some(EngineError::Conflict(_))) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(EngineError::Conflict("The file is being changed concurrently; try again.".into()).into())
    }

    // -----------------------------------------------------------------------
    // Resumable uploads
    // -----------------------------------------------------------------------

    /// An upload session the caller started.
    async fn upload_session(&self, tess: &str, upload_id: &str) -> Result<(Document, u64, Map<String, Value>)> {
        self.files_tessellation(tess)?;
        let missing = || not_found(format!("Upload {} not found (it may have expired).", upload_id));
        let id = Ulid::from_string(upload_id).map_err(|_| missing())?;
        if !self.tessellation_exists(UPLOADS_TESSELLATION) {
            return Err(missing());
        }
        let (doc, seq) = self.read_latest(&DocKey::new(UPLOADS_TESSELLATION, id)).await?;
        let doc = doc.ok_or_else(missing)?;
        let map = as_map(&doc);
        let mine = map.get("by").and_then(Value::as_str) == Some(caller_login().as_str());
        let admin = crate::access::caller().is_some_and(|p| p.is_admin());
        if map.get("tessellation").and_then(Value::as_str) != Some(tess) || !(mine || admin) {
            return Err(missing());
        }
        Ok((doc, seq, map))
    }

    fn session_view(id: Ulid, map: &Map<String, Value>, ttl: Option<i64>) -> Value {
        json!({
            "id": id.to_string(),
            "path": format!("{}{}", map.get("path").and_then(Value::as_str).unwrap_or("/"), map.get("name").and_then(Value::as_str).unwrap_or("")),
            "offset": map.get("offset").cloned().unwrap_or(json!(0)),
            "size": map.get("size").cloned().unwrap_or(Value::Null),
            "expires_at": ttl.and_then(UtcTime::from_millis).map(time_text),
        })
    }

    /// Start a resumable upload to `file_path`. `size`, if given, is checked at completion.
    pub async fn begin_upload(&self, tess: &str, file_path: &str, options: UploadOptions, size: Option<u64>) -> Result<Value> {
        self.files_tessellation(tess)?;
        self.ensure_uploads()?;
        self.ensure_writable()?;
        let (path, name) = files::split_file_path(file_path)?;
        let max = self.config.files.max_file_mb.saturating_mul(1024 * 1024);
        if let Some(size) = size.filter(|s| max > 0 && *s > max) {
            return Err(EngineError::TooLarge(format!("The file is {} MB; the limit is {} MB (files.max_file_mb).", size / (1024 * 1024), self.config.files.max_file_mb)).into());
        }
        self.check_file_space(size.unwrap_or(0))?;
        if let Some(size) = size {
            self.check_quota(&caller_login(), tess, size, self.find_file(tess, &path, &name).await?.is_none()).await?;
        }
        self.disk_used.fetch_sub(size.unwrap_or(0), Ordering::Relaxed);
        let id = self.new_document_id(tess);
        let map = json!({
            "tessellation": tess, "path": path, "name": name, "size": size, "offset": 0,
            "declared_type": options.content_type, "modified_at": options.modified_at.map(time_text), "created_at": options.created_at.map(time_text),
            "by": caller_login(), "started_at": now_text(),
        });
        let Value::Object(map) = map else { unreachable!() };
        let ttl = jiff::Timestamp::now().as_millisecond() + 24 * 3_600_000;
        self.ensure_system_tessellation(UPLOADS_TESSELLATION)?;
        let doc = document(UPLOADS_TESSELLATION, id, map.clone(), Some(ttl));
        let items = vec![BatchItem { key: DocKey::new(UPLOADS_TESSELLATION, id), op: WalOp::Put(doc), expected_seq: Some(0) }];
        files::as_internal(self.commit(items)).await?;
        Ok(Self::session_view(id, &map, Some(ttl)))
    }

    /// An upload session's state (how much has arrived).
    pub async fn upload_status(&self, tess: &str, upload_id: &str) -> Result<Value> {
        let (doc, _, map) = self.upload_session(tess, upload_id).await?;
        Ok(Self::session_view(doc.id, &map, doc.ttl))
    }

    /// Add bytes to an upload at `offset`, which must be where the last part ended.
    pub async fn upload_part<S, B, E>(&self, tess: &str, upload_id: &str, offset: u64, mut body: S) -> Result<Value>
    where
        S: Stream<Item = std::result::Result<B, E>> + Unpin,
        B: AsRef<[u8]>,
        E: std::fmt::Display,
    {
        self.ensure_writable()?;
        let (session, seq, mut map) = self.upload_session(tess, upload_id).await?;
        let current = map.get("offset").and_then(Value::as_u64).unwrap_or(0);
        if offset != current {
            return Err(EngineError::Conflict(format!("The upload is at byte {}; send the part that starts there.", current)).into());
        }
        let mut manifest = match map.get("content").and_then(|c| c.get("manifest")).and_then(Value::as_str).and_then(blobs::parse_chunk_id) {
            Some(id) => Manifest::decode(&self.read_file_chunk(id).await?)?,
            None => Manifest::default(),
        };
        let name = map.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        let declared = map.get("declared_type").and_then(Value::as_str).map(String::from);
        let mut content_type = map.get("content_type").and_then(Value::as_str).map(String::from);
        let max = self.config.files.max_file_mb.saturating_mul(1024 * 1024);
        let expected = map.get("size").and_then(Value::as_u64);
        let mut pins = Pins::new(self.blobs.clone());
        let mut chunker = Chunker::default();
        let mut head = Vec::new();
        let mut size = current;
        loop {
            let (ready, done) = match body.next().await {
                Some(Ok(bytes)) => {
                    let bytes = bytes.as_ref();
                    size += bytes.len() as u64;
                    if (max > 0 && size > max) || expected.is_some_and(|e| size > e) {
                        return Err(EngineError::TooLarge("The upload is larger than its declared size or files.max_file_mb.".into()).into());
                    }
                    if head.len() < 8192 {
                        head.extend_from_slice(&bytes[..bytes.len().min(8192 - head.len())]);
                    }
                    (chunker.push(bytes), false)
                }
                Some(Err(e)) => return Err(invalid(format!("The part was interrupted: {}", e))),
                // Each part ends a chunk, so a session is just its chunks.
                None => (std::mem::take(&mut chunker).finish(), true),
            };
            if !ready.is_empty() {
                let kind = content_type.get_or_insert_with(|| files::sniff_type(&head, &name, declared.as_deref())).clone();
                let compress = files::should_compress(&kind);
                for chunk in ready {
                    let len = chunk.len() as u32;
                    let (back, stored) = self.put_chunk(pins, chunk, compress).await?;
                    pins = back;
                    manifest.chunks.push((stored.id, len));
                }
            }
            if done {
                break;
            }
        }
        let (pins, stored) = self.put_chunk(pins, manifest.encode(), true).await?;
        let store = self.blobs.clone();
        tokio::task::spawn_blocking(move || store.sync()).await.map_err(|e| anyhow!("{}", e))??;
        map.insert("offset".into(), json!(size));
        map.insert("content".into(), json!({ "manifest": blobs::chunk_hex(&stored.id) }));
        if let Some(kind) = &content_type {
            map.insert("content_type".into(), json!(kind));
        }
        let doc = document(UPLOADS_TESSELLATION, session.id, map.clone(), session.ttl);
        let items = vec![BatchItem { key: DocKey::new(UPLOADS_TESSELLATION, session.id), op: WalOp::Put(doc), expected_seq: Some(seq) }];
        if !files::as_internal(self.commit(items)).await? {
            return Err(EngineError::Conflict("Another part of this upload arrived at the same time; check the offset and resend.".into()).into());
        }
        drop(pins);
        Ok(Self::session_view(session.id, &map, session.ttl))
    }

    /// Finish an upload: the file is created (or gets a new version).
    pub async fn complete_upload(&self, tess: &str, upload_id: &str) -> Result<UploadResult> {
        self.ensure_uploads()?;
        self.ensure_writable()?;
        let (session, seq, map) = self.upload_session(tess, upload_id).await?;
        let size = map.get("offset").and_then(Value::as_u64).unwrap_or(0);
        if let Some(expected) = map.get("size").and_then(Value::as_u64) {
            if expected != size {
                return Err(invalid(format!("The upload has {} of {} bytes.", size, expected)));
            }
        }
        let manifest = match map.get("content").and_then(|c| c.get("manifest")).and_then(Value::as_str).and_then(blobs::parse_chunk_id) {
            Some(id) => Manifest::decode(&self.read_file_chunk(id).await?)?,
            None => Manifest::default(),
        };
        // The hash covers the whole file, read back in order.
        let mut pins = Pins::new(self.blobs.clone());
        let mut sha = Sha256::new();
        let mut head = Vec::new();
        let mut compressed = false;
        for (id, _) in &manifest.chunks {
            let data = self.read_file_chunk(*id).await?;
            sha.update(data.as_slice());
            if head.len() < 8192 {
                head.extend_from_slice(&data[..data.len().min(8192 - head.len())]);
            }
            compressed |= self.blobs.is_compressed(id).unwrap_or(false);
        }
        // Keep the chunks pinned until the file's document references them.
        let store = self.blobs.clone();
        let ids: Vec<ChunkId> = manifest.chunks.iter().map(|(id, _)| *id).collect();
        pins = tokio::task::spawn_blocking(move || {
            for id in ids {
                store.pin_existing(&id, &mut pins);
            }
            pins
        })
        .await
        .map_err(|e| anyhow!("{}", e))?;
        let name = map.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        let path = map.get("path").and_then(Value::as_str).unwrap_or("/").to_string();
        let declared = map.get("declared_type").and_then(Value::as_str).map(String::from);
        let content_type = map.get("content_type").and_then(Value::as_str).map(String::from).unwrap_or_else(|| files::sniff_type(&head, &name, declared.as_deref()));
        let parse = |k: &str| map.get(k).and_then(Value::as_str).and_then(crate::clock::parse_rfc3339).map(UtcTime);
        let options = UploadOptions { content_type: declared.clone(), modified_at: parse("modified_at"), created_at: parse("created_at") };
        let staged = Staged { manifest, size, sha256: hex::encode(sha.finalize()), content_type, compressed };
        let result = self.commit_file(tess, &path, &name, &options, staged, pins, None, None).await?;
        let items = vec![BatchItem {
            key: DocKey::new(UPLOADS_TESSELLATION, session.id),
            op: WalOp::Delete { tessellation: UPLOADS_TESSELLATION.into(), id: session.id },
            expected_seq: Some(seq),
        }];
        let _ = files::as_internal(self.commit(items)).await;
        Ok(result)
    }

    /// Abandon an upload; its chunks are freed by garbage collection.
    pub async fn abort_upload(&self, tess: &str, upload_id: &str) -> Result<()> {
        self.ensure_writable()?;
        let (session, _, _) = self.upload_session(tess, upload_id).await?;
        let items = vec![BatchItem {
            key: DocKey::new(UPLOADS_TESSELLATION, session.id),
            op: WalOp::Delete { tessellation: UPLOADS_TESSELLATION.into(), id: session.id },
            expected_seq: None,
        }];
        files::as_internal(self.commit(items)).await?;
        Ok(())
    }

    /// Store one chunk on the blocking pool, keeping the disk limit.
    async fn put_chunk(&self, mut pins: Pins, chunk: Vec<u8>, compress: bool) -> Result<(Pins, blobs::Stored)> {
        let store = self.blobs.clone();
        let (pins, stored) = tokio::task::spawn_blocking(move || {
            let stored = store.put(&chunk, compress, &mut pins);
            (pins, stored)
        })
        .await
        .map_err(|e| anyhow!("{}", e))?;
        let stored = stored?;
        self.check_file_space(stored.bytes)?;
        Ok((pins, stored))
    }

    /// Count `added` bytes against `storage.disk_mb` and refuse when over it.
    fn check_file_space(&self, added: u64) -> Result<()> {
        let used = self.disk_used.fetch_add(added, Ordering::Relaxed) + added;
        let limit = self.live().disk_mb.saturating_mul(1024 * 1024);
        if used > limit {
            return Err(EngineError::DiskFull(format!(
                "The data directory uses {} MB, over its {} MB limit (storage.disk_mb). Delete files, or raise the limit on the Settings page.",
                used / (1024 * 1024),
                limit / (1024 * 1024)
            ))
            .into());
        }
        Ok(())
    }

    /// Keep at most `files.max_versions` earlier versions, and none older than `files.version_days`.
    fn trim_versions(&self, mut versions: Vec<Value>) -> Vec<Value> {
        versions.truncate(self.config.files.max_versions);
        if self.config.files.version_days > 0 {
            let cutoff = UtcTime::now().minus(jiff::SignedDuration::from_secs((self.config.files.version_days as i64).saturating_mul(86_400)));
            versions.retain(|v| {
                v.get("uploaded_at")
                    .and_then(Value::as_str)
                    .and_then(crate::clock::parse_rfc3339)
                    .is_none_or(|t| UtcTime(t) >= cutoff)
            });
        }
        versions
    }

    /// A file's document, if the caller can see it.
    pub(crate) async fn visible_file(&self, tess: &str, id: &str) -> Result<(Document, u64)> {
        self.files_tessellation(tess)?;
        let missing = || not_found(format!("File {} not found in '{}'.", id, tess));
        let id = Ulid::from_string(id).map_err(|_| missing())?;
        let (doc, seq) = self.read_latest(&DocKey::new(tess, id)).await?;
        let doc = doc.filter(|d| self.caller_scope(tess, Action::Read).allows(d)).ok_or_else(missing)?;
        Ok((doc, seq))
    }

    /// The file at a path (`folder/name`), if the caller can see it.
    pub async fn file_at_path(&self, tess: &str, file_path: &str) -> Result<Document> {
        self.files_tessellation(tess)?;
        let (path, name) = files::split_file_path(file_path)?;
        let read = self.caller_scope(tess, Action::Read);
        match self.find_file(tess, &path, &name).await? {
            Some((doc, _)) if read.allows(&doc) => Ok(read.mask(doc)),
            _ => Err(not_found(format!("No file at {}{} in '{}'.", path, name, tess))),
        }
    }

    /// A version of a file's content (the current one by default).
    pub async fn file_content(&self, tess: &str, id: &str, version: Option<u64>) -> Result<FileContent> {
        let (doc, _) = self.visible_file(tess, id).await?;
        let map = as_map(&doc);
        let current = map.get("version").and_then(Value::as_u64).unwrap_or(1);
        let entry = match version {
            None => Value::Object(map.clone()),
            Some(v) if v == current => Value::Object(map.clone()),
            Some(v) => map
                .get("versions")
                .and_then(Value::as_array)
                .and_then(|list| list.iter().find(|e| e.get("version").and_then(Value::as_u64) == Some(v)).cloned())
                .ok_or_else(|| not_found(format!("File {} has no version {} (it may have expired).", id, v)))?,
        };
        let manifest_id = entry
            .get("content")
            .and_then(|c| c.get("manifest"))
            .and_then(Value::as_str)
            .and_then(blobs::parse_chunk_id)
            .ok_or_else(|| anyhow!("file {} has no content reference", id))?;
        let manifest = Manifest::decode(&self.read_file_chunk(manifest_id).await?)?;
        Ok(FileContent {
            id: doc.id,
            name: map.get("name").and_then(Value::as_str).unwrap_or("file").to_string(),
            content_type: entry.get("content_type").and_then(Value::as_str).unwrap_or("application/octet-stream").to_string(),
            size: manifest.size(),
            sha256: entry.get("sha256").and_then(Value::as_str).unwrap_or_default().to_string(),
            version: entry.get("version").and_then(Value::as_u64).unwrap_or(current),
            modified_at: entry.get("modified_at").and_then(Value::as_str).map(String::from),
            manifest,
        })
    }

    /// Read one chunk of file content: from this hex's chunk store, or when
    /// it isn't here (not replicated yet) or can't be rebuilt, from another
    /// hex in the lattice, keeping a copy.
    pub async fn read_file_chunk(&self, id: ChunkId) -> Result<Arc<Vec<u8>>> {
        match self.read_local_chunk(id).await {
            Ok(data) => Ok(data),
            Err(local) => match self.fetch_chunk(id).await {
                Ok(data) => Ok(data),
                Err(remote) => Err(EngineError::Unavailable(format!(
                    "The file's content can't be read on this hex ({:#}) or fetched from another ({:#}).",
                    local, remote
                ))
                .into()),
            },
        }
    }

    /// A file's thumbnail: (bytes, content type, chunk ID for caching).
    pub async fn file_thumbnail(&self, tess: &str, id: &str) -> Result<(Arc<Vec<u8>>, String, String)> {
        let (doc, _) = self.visible_file(tess, id).await?;
        let map = as_map(&doc);
        let thumb = map.get("thumbnail").ok_or_else(|| not_found(format!("File {} has no thumbnail.", id)))?;
        let chunk = thumb.get("chunk").and_then(Value::as_str).and_then(blobs::parse_chunk_id).ok_or_else(|| anyhow!("bad thumbnail reference"))?;
        let content_type = thumb.get("content_type").and_then(Value::as_str).unwrap_or("image/jpeg").to_string();
        Ok((self.read_file_chunk(chunk).await?, content_type, blobs::chunk_hex(&chunk)))
    }

    /// Read one chunk from this hex's chunk store only.
    pub async fn read_local_chunk(&self, id: ChunkId) -> Result<Arc<Vec<u8>>> {
        let store = self.blobs.clone();
        tokio::task::spawn_blocking(move || store.get(&id)).await.map_err(|e| anyhow!("{}", e))?
    }

    // -----------------------------------------------------------------------
    // Content across the lattice
    // -----------------------------------------------------------------------

    /// The content key, sealed for other hexes (hex).
    pub(crate) fn sealed_content_key(&self) -> String {
        let key = self.catalog.lock().unwrap().content_key.clone();
        hex::decode(&key).map(|k| hex::encode(self.lattice_keys.seal(&k, CONTENT_KEY_AAD))).unwrap_or_default()
    }

    /// Use the Overseer's content key, so chunks have the same IDs on every hex.
    pub(crate) fn adopt_content_key(&self, sealed: &str) -> Result<()> {
        if sealed.is_empty() {
            return Ok(());
        }
        let key = hex::decode(sealed)
            .ok()
            .and_then(|s| self.lattice_keys.open(&s, CONTENT_KEY_AAD))
            .and_then(|k| <[u8; 32]>::try_from(k).ok())
            .ok_or_else(|| anyhow!("the Overseer's content key can't be opened with this hex's lattice key"))?;
        let mut catalog = self.catalog.lock().unwrap();
        if catalog.content_key == hex::encode(key) {
            return Ok(());
        }
        catalog.content_key = hex::encode(key);
        self.save_catalog(&catalog)?;
        drop(catalog);
        self.blobs.set_content_key(key);
        info!("🔑 Adopted the lattice's content key for file chunks.");
        Ok(())
    }

    /// Change the catalog and save it.
    pub(crate) fn update_catalog(&self, change: impl FnOnce(&mut crate::catalog::Catalog)) -> Result<()> {
        let mut catalog = self.catalog.lock().unwrap();
        change(&mut catalog);
        self.save_catalog(&catalog)
    }

    /// Give a replicated tessellation the Overseer's kind (e.g. "files").
    pub(crate) fn set_replicated_kind(&self, name: &str, kind: &str) -> Result<()> {
        let mut catalog = self.catalog.lock().unwrap();
        if let Some(info) = catalog.tessellations.get_mut(name) {
            if info.kind != kind {
                info.kind = kind.to_string();
                self.save_catalog(&catalog)?;
            }
        }
        Ok(())
    }

    /// True for tessellations whose documents reference file content.
    pub(crate) fn holds_files(&self, tess: &str) -> bool {
        tess == TRASH_TESSELLATION || tess == approvals::APPROVALS_TESSELLATION || self.tessellation_info(tess).is_some_and(|i| i.is_files())
    }

    pub(crate) fn queue_chunk_sync(&self, manifest: ChunkId) {
        let _ = self.file_sync.tx.send(SyncItem::Content(manifest));
    }

    pub(crate) fn queue_thumbnail_sync(&self, chunk: ChunkId) {
        let _ = self.file_sync.tx.send(SyncItem::Thumbnail(chunk));
    }

    /// Look for file content this hex is missing, soon.
    pub fn request_chunk_catch_up(&self) {
        self.file_sync.scan.notify_one();
    }

    /// Copy a chunk from another hex (the Overseer first) and keep it.
    pub(crate) async fn fetch_chunk(&self, id: ChunkId) -> Result<Arc<Vec<u8>>> {
        match self.fetch_chunk_if_any(id).await {
            Ok(Some(data)) => Ok(data),
            Ok(None) => Err(anyhow!("no hex has chunk {}", blobs::chunk_hex(&id))),
            Err(e) => Err(e),
        }
    }

    /// `fetch_chunk`, telling a chunk no hex has (`None`: every other active hex answered so)
    /// from one that couldn't be asked for or copied (an error).
    async fn fetch_chunk_if_any(&self, id: ChunkId) -> Result<Option<Arc<Vec<u8>>>> {
        let peers: Vec<crate::network::discovery::PeerHex> = {
            let peers = self.peers.lock().await;
            let me = self.id.to_string();
            // The Oracle holds no files.
            let mut list: Vec<_> = peers.iter().filter(|p| p.status == "active" && p.hex.id != me && p.hex.role != crate::network::discovery::ROLE_ORACLE).map(|p| p.hex.clone()).collect();
            list.sort_by_key(|p| p.role != crate::network::discovery::ROLE_OVERSEER);
            list
        };
        if peers.is_empty() {
            return Err(anyhow!("no other hex is reachable"));
        }
        let client = self.peer_client().await?;
        let path = format!("/lattice/chunks/{}", blobs::chunk_hex(&id));
        let mut last = None;
        for peer in peers {
            let url = format!("{}{}", crate::replication::peer_base_url(&peer), path);
            match self.signed_get(client, &url, &path).await {
                Ok(Some((compress, sealed))) => {
                    let Some(plain) = self.lattice_keys.open(&sealed, &id) else {
                        last = Some(anyhow!("hex '{}' sent a chunk this hex can't open", peer.name));
                        continue;
                    };
                    let store = self.blobs.clone();
                    let kept = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                        let mut pins = Pins::new(store.clone());
                        store.put_copy(&id, &plain, compress, &mut pins)?;
                        store.sync()?;
                        Ok(plain)
                    })
                    .await
                    .map_err(|e| anyhow!("{}", e))?;
                    match kept {
                        Ok(plain) => {
                            self.file_sync.fetched.fetch_add(1, Ordering::Relaxed);
                            return Ok(Some(Arc::new(plain)));
                        }
                        Err(e) => last = Some(e),
                    }
                }
                Ok(None) => {}
                Err(e) => last = Some(e),
            }
        }
        self.file_sync.failed.fetch_add(1, Ordering::Relaxed);
        last.map_or(Ok(None), Err)
    }

    /// True if no hex has this chunk: every other hex this one knows is active and answered
    /// that it doesn't (or there is no other).
    async fn chunk_is_nowhere(&self, id: ChunkId) -> bool {
        let others: Vec<bool> = {
            let peers = self.peers.lock().await;
            let me = self.id.to_string();
            peers.iter().filter(|p| p.hex.id != me && p.hex.role != crate::network::discovery::ROLE_ORACLE).map(|p| p.status == "active").collect()
        };
        !self.blobs.contains(&id) && others.iter().all(|active| *active) && (others.is_empty() || matches!(self.fetch_chunk_if_any(id).await, Ok(None)))
    }

    /// A signed GET to another hex: `Some((compressed, body))`, or `None` for 404.
    async fn signed_get(&self, client: &reqwest::Client, url: &str, path: &str) -> Result<Option<(bool, Vec<u8>)>> {
        let keys = &self.lattice_keys;
        for index in 0..keys.len() {
            let signature = keys.sign_request_with(index, "GET", path, b"");
            let response = client
                .get(url)
                .timeout(Duration::from_secs(120))
                .header(crate::replication::LATTICE_SIGNATURE_HEADER, &signature)
                .header(crate::kms::MANAGED_KEY_HEADER, self.config.storage.key.key_id.as_str())
                .send()
                .await
                .map_err(|e| anyhow!("GET {}: {}", url, e))?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && index + 1 < keys.len() {
                continue;
            }
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(anyhow!("GET {} returned {}", url, status));
            }
            let compressed = response.headers().get("x-hexdb-compress").is_some_and(|v| v == "1");
            let body = crate::replication::verified_body(self, url, &signature, response).await?;
            return Ok(Some((compressed, body)));
        }
        Ok(None)
    }

    /// Make sure a file's chunks are all here.
    async fn sync_manifest(&self, manifest: ChunkId) -> Result<()> {
        let bytes = if self.blobs.contains(&manifest) { self.read_local_chunk(manifest).await? } else { self.fetch_chunk(manifest).await? };
        let missing: Vec<ChunkId> = Manifest::decode(&bytes)?.chunks.into_iter().map(|(id, _)| id).filter(|id| !self.blobs.contains(id)).collect();
        let results: Vec<Result<Arc<Vec<u8>>>> = futures::stream::iter(missing).map(|id| self.fetch_chunk(id)).buffer_unordered(4).collect().await;
        if let Some(e) = results.into_iter().find_map(Result::err) {
            return Err(e);
        }
        self.content_copied(manifest);
        Ok(())
    }

    /// Queue every file whose content may be missing here.
    async fn scan_for_missing_content(&self) -> Result<usize> {
        let mut manifests = HashSet::new();
        let mut thumbnails = HashSet::new();
        for (tess, _) in self.tessellation_details().into_iter().filter(|(name, _)| self.holds_files(name)) {
            let mut after = None;
            loop {
                let page = self.list_documents(&tess, after, 1000).await?;
                for doc in &page.documents {
                    manifests.extend(manifests_of_doc(doc));
                    thumbnails.extend(thumbnail_of_doc(doc));
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        // Content no document refers to any more won't come: stop waiting for it.
        self.content_still_referenced(&manifests);
        let mut queued = 0;
        for manifest in manifests {
            // A manifest that's here usually means its chunks are too; check them anyway (cheap).
            self.queue_chunk_sync(manifest);
            queued += 1;
        }
        for chunk in thumbnails.into_iter().filter(|c| !self.blobs.contains(c)) {
            self.queue_thumbnail_sync(chunk);
            queued += 1;
        }
        Ok(queued)
    }

    /// On the Overseer: bring back thumbnails this hex doesn't have, from another hex, or
    /// (when none has them) by making them again from the file's content. A document naming a
    /// thumbnail that exists nowhere also keeps lattice backups from being taken.
    ///
    /// With `files.extract` off HexDB doesn't read files, so nothing is made again and the
    /// thumbnail stays missing until an operator decides: `drop_lost` takes thumbnails no hex
    /// has off their files, which then wait for extraction like any file uploaded with it off.
    /// Never done unasked: a hex that's only down for a while may hold the last copy.
    pub(crate) async fn repair_thumbnails(&self, drop_lost: bool) -> Result<ThumbnailRepair> {
        let extract = self.config.files.extract;
        let mut report = ThumbnailRepair::default();
        for (tess, info) in self.tessellation_details() {
            if !info.is_files() && tess != TRASH_TESSELLATION {
                continue;
            }
            let mut after = None;
            loop {
                let page = self.list_documents(&tess, after, 1000).await?;
                for doc in &page.documents {
                    let Some(chunk) = thumbnail_of_doc(doc).filter(|c| !self.blobs.contains(c)) else { continue };
                    if self.fetch_chunk(chunk).await.is_ok() {
                        report.copied += 1;
                    } else if extract && tess != TRASH_TESSELLATION {
                        self.queue_extraction(&tess, doc.id, true);
                        report.queued += 1;
                    } else if (extract || (drop_lost && self.chunk_is_nowhere(chunk).await)) && self.drop_thumbnail(&tess, doc.id, chunk).await? {
                        report.dropped += 1;
                    } else {
                        report.missing += 1;
                    }
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        if report.copied + report.queued + report.dropped > 0 {
            info!("🖼️ Thumbnails missing here: copied {} from other hexes, making {} again, dropped {}.", report.copied, report.queued, report.dropped);
        }
        if report.missing > 0 {
            warn!(
                "⚠️ {} thumbnail(s) are on no hex that answers, and files.extract is off, so they aren't made again. Lattice backups wait for them: bring back a hex that has them, or drop them with POST /scrub?drop_lost_thumbnails=true.",
                report.missing
            );
        }
        Ok(report)
    }

    /// Take a lost thumbnail off its file, which waits for extraction again: a trashed file's
    /// is made once it's restored, any other's once extraction is on.
    async fn drop_thumbnail(&self, tess: &str, id: Ulid, chunk: ChunkId) -> Result<bool> {
        let key = DocKey::new(tess, id);
        let (Some(doc), seq) = self.read_latest(&key).await? else { return Ok(false) };
        let mut map = as_map(&doc);
        if thumbnail_of(&map) != Some(chunk) {
            return Ok(false);
        }
        map.remove("thumbnail");
        map.insert("extract".into(), json!({ "status": "pending" }));
        let doc = document(tess, id, map, doc.ttl);
        // Changed meanwhile (replaced, restored, purged): the next check looks again.
        files::as_internal(self.commit(vec![BatchItem { key, op: WalOp::Put(doc), expected_seq: Some(seq) }])).await
    }

    /// Copy missing file content from other hexes: what replication brings,
    /// and a full check after a full sync and every 10 minutes.
    pub async fn run_file_sync(self: Arc<Self>, mut shutdown: watch::Receiver<()>) {
        let Some(mut rx) = self.file_sync.rx.lock().unwrap().take() else { return };
        let started = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(600));
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tick.tick() => {
                    if !self.is_writable() {
                        if let Err(e) = self.scan_for_missing_content().await {
                            debug!("Couldn't scan for missing file content: {:#}", e);
                        }
                    } else if started.elapsed() >= Duration::from_secs(60) {
                        // Not right at startup: other hexes that have them may not be known yet.
                        if let Err(e) = self.repair_thumbnails(false).await {
                            warn!("⚠️ Couldn't check for missing thumbnails: {:#}", e);
                        }
                    }
                }
                _ = self.file_sync.scan.notified() => {
                    if let Err(e) = self.scan_for_missing_content().await {
                        debug!("Couldn't scan for missing file content: {:#}", e);
                    }
                }
                job = rx.recv() => {
                    let Some(first) = job else { break };
                    let mut batch = HashSet::from([first]);
                    while let Ok(more) = rx.try_recv() {
                        batch.insert(more);
                        if batch.len() >= 256 {
                            break;
                        }
                    }
                    for item in batch {
                        match item {
                            SyncItem::Content(manifest) => {
                                if let Err(e) = self.sync_manifest(manifest).await {
                                    debug!("Couldn't copy file content {}: {:#}", blobs::chunk_hex(&manifest), e);
                                }
                            }
                            SyncItem::Thumbnail(chunk) if !self.blobs.contains(&chunk) => {
                                if let Err(e) = self.fetch_chunk(chunk).await {
                                    debug!("Couldn't copy thumbnail {}: {:#}", blobs::chunk_hex(&chunk), e);
                                }
                            }
                            SyncItem::Thumbnail(_) => {}
                        }
                    }
                }
            }
        }
    }

    /// Chunk store statistics, with lattice copying counters.
    pub fn files_stats(&self) -> blobs::BlobStats {
        let mut stats = self.blobs.stats();
        stats.fetched_from_peers = self.file_sync.fetched.load(Ordering::Relaxed);
        stats.fetch_failures = self.file_sync.failed.load(Ordering::Relaxed);
        stats.parser_sandbox = crate::extract::sandbox::stats();
        stats.tools = crate::tools::status();
        stats
    }

    /// Make an earlier version current again. The version being replaced is
    /// kept as the newest earlier version, so a rollback can be undone.
    pub async fn restore_file_version(&self, tess: &str, id: &str, version: u64) -> Result<Document> {
        let write = self.caller_scope(tess, Action::Restore);
        let read = self.caller_scope(tess, Action::Read);
        self.restore_version_as(tess, id, version, &write, &read, &caller_login()).await
    }

    /// `restore_file_version` within the given scopes, recorded as by `by`
    /// (a rolled-back submission restores as its reviewer, whatever their role).
    pub(crate) async fn restore_version_as(&self, tess: &str, id: &str, version: u64, write: &crate::access::Scope, read: &crate::access::Scope, by: &str) -> Result<Document> {
        self.ensure_writable()?;
        self.files_tessellation(tess)?;
        let missing = || not_found(format!("File {} not found in '{}'.", id, tess));
        let ulid = Ulid::from_string(id).map_err(|_| missing())?;
        for _ in 0..MAX_WRITE_RETRIES {
            let (doc, seq) = self.read_latest(&DocKey::new(tess, ulid)).await?;
            let doc = doc.filter(|d| read.allows(d)).ok_or_else(missing)?;
            if !write.allows(&doc) {
                return Err(EngineError::Forbidden(format!("Your role may not restore versions of this file in '{}'.", tess)).into());
            }
            let mut map = as_map(&doc);
            let current = map.get("version").and_then(Value::as_u64).unwrap_or(1);
            if version == current {
                return Ok(read.mask(doc));
            }
            let earlier: Vec<Value> = map.get("versions").and_then(Value::as_array).cloned().unwrap_or_default();
            let entry = earlier
                .iter()
                .find(|e| e.get("version").and_then(Value::as_u64) == Some(version))
                .cloned()
                .ok_or_else(|| not_found(format!("File {} has no version {} (it may have expired).", id, version)))?;
            let mut versions = vec![version_entry(&map)];
            versions.extend(earlier);
            for key in ["size", "content_type", "sha256", "content", "modified_at"] {
                match entry.get(key) {
                    Some(value) => map.insert(key.into(), value.clone()),
                    None => map.remove(key),
                };
            }
            map.insert("version".into(), json!(current + 1));
            map.insert("versions".into(), Value::Array(self.trim_versions(versions)));
            map.insert("uploaded_at".into(), json!(now_text()));
            map.insert("uploaded_by".into(), json!(by));
            map.insert("restored_from".into(), json!(version));
            map.remove("meta");
            map.remove("thumbnail");
            map.remove("ai");
            map.insert("extract".into(), json!({ "status": "pending" }));
            let doc = document(tess, doc.id, map, doc.ttl);
            let items = vec![BatchItem { key: DocKey::new(tess, doc.id), op: WalOp::Put(doc.clone()), expected_seq: Some(seq) }];
            if files::as_internal(self.commit(items)).await? {
                self.queue_extraction(tess, doc.id, false);
                return Ok(read.mask(doc));
            }
        }
        Err(EngineError::Conflict("The file is being changed concurrently; try again.".into()).into())
    }

    /// Files in the trash that came from `tess` and the caller can see.
    pub async fn list_trash(&self, tess: &str) -> Result<Vec<Document>> {
        self.files_tessellation(tess)?;
        if !self.tessellation_exists(TRASH_TESSELLATION) {
            return Ok(Vec::new());
        }
        let read = self.caller_scope(tess, Action::Read);
        let filter = Filter::parse(&json!({ "from": tess }))?;
        Ok(self
            .matching_documents(TRASH_TESSELLATION, &filter)
            .await?
            .into_iter()
            .filter(|d| {
                let mut as_file = d.clone();
                as_file.tessellation = tess.to_string();
                read.allows(&as_file)
            })
            .map(|d| read.mask(d))
            .collect())
    }

    /// A trashed file from `tess`, if the caller can see it and `action` it.
    async fn trashed_file(&self, tess: &str, id: &str, action: Action) -> Result<(Document, u64)> {
        self.files_tessellation(tess)?;
        let missing = || not_found(format!("File {} is not in the trash of '{}'.", id, tess));
        let id = Ulid::from_string(id).map_err(|_| missing())?;
        if !self.tessellation_exists(TRASH_TESSELLATION) {
            return Err(missing());
        }
        let (doc, seq) = self.read_latest(&DocKey::new(TRASH_TESSELLATION, id)).await?;
        let doc = doc.ok_or_else(missing)?;
        if as_map(&doc).get("from").and_then(Value::as_str) != Some(tess) {
            return Err(missing());
        }
        let mut as_file = doc.clone();
        as_file.tessellation = tess.to_string();
        if !self.caller_scope(tess, Action::Read).allows(&as_file) {
            return Err(missing());
        }
        if !self.caller_scope(tess, action).allows(&as_file) {
            return Err(EngineError::Forbidden(format!("Your role may not {} this file in '{}'.", action.name(), tess)).into());
        }
        Ok((doc, seq))
    }

    /// Put a trashed file back, optionally under another name or folder.
    pub async fn restore_file(&self, tess: &str, id: &str, name: Option<&str>, path: Option<&str>) -> Result<Document> {
        self.ensure_writable()?;
        let (trashed, seq) = self.trashed_file(tess, id, Action::Restore).await?;
        let mut map = as_map(&trashed);
        for key in TRASH_FIELDS {
            map.remove(*key);
        }
        if let Some(name) = name {
            files::validate_name(name)?;
            map.insert("name".into(), json!(name));
        }
        if let Some(path) = path {
            map.insert("path".into(), json!(files::normalize_path(path)?));
        }
        let doc = document(tess, trashed.id, map, None);
        if !self.caller_scope(tess, Action::Restore).allows(&doc) {
            return Err(EngineError::Forbidden(format!("Your role may not store this file in '{}'.", tess)).into());
        }
        let items = vec![
            BatchItem { key: DocKey::new(TRASH_TESSELLATION, trashed.id), op: WalOp::Delete { tessellation: TRASH_TESSELLATION.into(), id: trashed.id }, expected_seq: Some(seq) },
            BatchItem { key: DocKey::new(tess, doc.id), op: WalOp::Put(doc.clone()), expected_seq: None },
        ];
        match files::as_internal(self.commit(items)).await {
            Ok(true) => {
                // Does nothing unless its metadata or thumbnail is out of date.
                self.queue_extraction(tess, doc.id, false);
                Ok(self.caller_scope(tess, Action::Read).mask(doc))
            }
            Ok(false) => Err(EngineError::Conflict("The file changed while being restored; try again.".into()).into()),
            Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::Conflict(_))) => Err(EngineError::Conflict(format!(
                "A file with the same name already exists in that folder. Restore it under another name (?name=) or folder (?path=). ({})",
                e
            ))
            .into()),
            Err(e) => Err(e),
        }
    }

    /// Delete a trashed file for good. False if it isn't in the trash.
    pub async fn purge_file(&self, tess: &str, id: &str) -> Result<bool> {
        self.quota_forget();
        self.ensure_writable()?;
        let (trashed, seq) = match self.trashed_file(tess, id, Action::Delete).await {
            Ok(found) => found,
            Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::NotFound(_))) => return Ok(false),
            Err(e) => return Err(e),
        };
        let op = WalOp::Delete { tessellation: TRASH_TESSELLATION.into(), id: trashed.id };
        let items = vec![BatchItem { key: DocKey::new(TRASH_TESSELLATION, trashed.id), op, expected_seq: Some(seq) }];
        files::as_internal(self.commit(items)).await
    }

    /// Purge every file in `tess`'s trash that the caller may change. Returns how many.
    pub async fn empty_trash(&self, tess: &str) -> Result<usize> {
        self.quota_forget();
        let mut purged = 0;
        for doc in self.list_trash(tess).await? {
            if self.purge_file(tess, &doc.id.to_string()).await.unwrap_or(false) {
                purged += 1;
            }
        }
        Ok(purged)
    }

    /// Drop a files tessellation's trashed files and submissions (when the tessellation is deleted).
    pub(crate) async fn drop_trash_of(&self, tess: &str) -> Result<()> {
        // Its submissions go with it (pending ones could never go live); the audit
        // trail keeps their decisions.
        for (holder, field) in [(TRASH_TESSELLATION, "from"), (approvals::APPROVALS_TESSELLATION, "tessellation")] {
            if !self.tessellation_exists(holder) {
                continue;
            }
            let filter = Filter::parse(&json!({ field: tess }))?;
            let items: Vec<BatchItem> = self
                .matching_documents(holder, &filter)
                .await?
                .into_iter()
                .map(|d| BatchItem { key: DocKey::new(holder, d.id), op: WalOp::Delete { tessellation: holder.into(), id: d.id }, expected_seq: None })
                .collect();
            for batch in items.chunks(1000) {
                files::as_internal(self.commit(batch.to_vec())).await?;
            }
        }
        Ok(())
    }

    /// Enforce the files rules on document writes made through the generic
    /// routes (see the module comment). Runs when a write is planned and again
    /// when it commits; the second pass changes nothing.
    pub(crate) async fn guard_file_writes(&self, items: &mut Vec<BatchItem>) -> Result<()> {
        if files::is_internal() {
            return Ok(());
        }
        let trashing: HashSet<Ulid> = items
            .iter()
            .filter(|i| i.key.tessellation == TRASH_TESSELLATION && matches!(i.op, WalOp::Put(_)))
            .map(|i| i.key.id)
            .collect();
        let mut added = Vec::new();
        for item in items.iter_mut() {
            let tess = item.key.tessellation.clone();
            if !self.tessellation_info(&tess).is_some_and(|i| i.is_files()) {
                continue;
            }
            match &mut item.op {
                WalOp::Put(doc) => {
                    let (previous, _) = self.read_latest(&item.key).await?;
                    let Some(previous) = previous else {
                        return Err(invalid(format!(
                            "Files are added by uploading their content: PUT /{}/_files/<folder>/<name>.",
                            tess
                        )));
                    };
                    restore_system_fields(doc, &previous)?;
                }
                WalOp::Delete { id, .. } => {
                    let id = *id;
                    if trashing.contains(&id) {
                        continue;
                    }
                    let (previous, _) = self.read_latest(&item.key).await?;
                    let Some(previous) = previous else { continue };
                    // Deleting a file needs `delete` (not only `write`), within the role's restrictions.
                    if let Some(principal) = crate::access::caller() {
                        if !principal.can(crate::auth::Permission::Delete, &tess) || !principal.scope(&tess, Action::Delete).allows(&previous) {
                            return Err(EngineError::Forbidden(format!("Your role may not delete this file in '{}'.", tess)).into());
                        }
                    }
                    added.push(self.trash_record(&tess, &previous, &caller_login()));
                }
                WalOp::Batch(_) => {}
            }
        }
        if !added.is_empty() {
            self.ensure_system_tessellation(TRASH_TESSELLATION)?;
            items.extend(added);
        }
        Ok(())
    }

    /// The trash entry for a file document deleted from `tess` by `by`.
    pub(crate) fn trash_record(&self, tess: &str, previous: &Document, by: &str) -> BatchItem {
        let mut map = as_map(previous);
        map.insert("from".into(), json!(tess));
        map.insert("trashed_at".into(), json!(now_text()));
        map.insert("trashed_by".into(), json!(by));
        let expires = jiff::Timestamp::now().as_millisecond() + (self.config.files.trash_days.max(1) as i64) * 86_400_000;
        let doc = document(TRASH_TESSELLATION, previous.id, map, Some(expires));
        BatchItem { key: DocKey::new(TRASH_TESSELLATION, previous.id), op: WalOp::Put(doc), expected_seq: None }
    }

    // -----------------------------------------------------------------------
    // Metadata extraction
    // -----------------------------------------------------------------------

    /// Queue a file for metadata extraction (`force`: even if it's up to date).
    pub(crate) fn queue_extraction(&self, tess: &str, id: Ulid, force: bool) {
        if self.config.files.extract {
            let _ = self.extract_queue.tx.send((tess.to_string(), id, force));
        }
    }

    /// Queue files for extraction again: one, or every file in the tessellation. Returns how many.
    pub async fn reextract_files(&self, tess: &str, id: Option<&str>) -> Result<usize> {
        self.ensure_writable()?;
        self.files_tessellation(tess)?;
        if !self.config.files.extract {
            return Err(invalid("Metadata extraction is turned off (files.extract = false)."));
        }
        if let Some(id) = id {
            let (doc, _) = self.visible_file(tess, id).await?;
            self.queue_extraction(tess, doc.id, true);
            return Ok(1);
        }
        let read = self.caller_scope(tess, Action::Read);
        let mut queued = 0;
        let mut after = None;
        loop {
            let page = self.list_documents(tess, after, 1000).await?;
            for doc in page.documents.iter().filter(|d| read.allows(d)) {
                self.queue_extraction(tess, doc.id, true);
                queued += 1;
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        Ok(queued)
    }

    /// True if a file's metadata is missing or older than its content or the extractors.
    fn needs_extraction(map: &Map<String, Value>) -> bool {
        let status = map.get("extract");
        let field = |k: &str| status.and_then(|s| s.get(k));
        field("status").and_then(Value::as_str) != Some("done")
            || field("version").and_then(Value::as_u64) != Some(crate::extract::VERSION)
            || field("sha256") != map.get("sha256")
    }

    /// Create missing file indexes and queue every file whose metadata is out
    /// of date. Run when this hex becomes the Overseer.
    async fn catch_up_extraction(&self) -> Result<usize> {
        let mut queued = 0;
        for (tess, info) in self.tessellation_details() {
            if !info.is_files() {
                continue;
            }
            if let Err(e) = self.ensure_file_indexes(&tess).await {
                warn!("⚠️ Couldn't create the indexes of '{}': {:#}", tess, e);
            }
            let mut after = None;
            loop {
                let page = self.list_documents(&tess, after, 1000).await?;
                for doc in &page.documents {
                    if Self::needs_extraction(&as_map(doc)) {
                        self.queue_extraction(&tess, doc.id, false);
                        queued += 1;
                    }
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        Ok(queued)
    }

    /// Extract metadata for queued files, one at a time, while this hex is the Overseer.
    pub async fn run_extraction(self: Arc<Self>, mut shutdown: watch::Receiver<()>) {
        let Some(mut rx) = self.extract_queue.rx.lock().unwrap().take() else { return };
        let mut caught_up = false;
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tick.tick() => {
                    // Catch up whenever this hex becomes the Overseer.
                    let writable = self.is_writable() && self.config.files.extract;
                    if writable && !caught_up {
                        match self.catch_up_extraction().await {
                            Ok(n) if n > 0 => info!("🔎 Queued {} file(s) for metadata extraction.", n),
                            Ok(_) => {}
                            Err(e) => warn!("⚠️ Couldn't list files needing extraction: {:#}", e),
                        }
                    }
                    caught_up = writable;
                }
                job = rx.recv() => {
                    let Some((tess, id, force)) = job else { break };
                    if !self.is_writable() {
                        continue;
                    }
                    if let Err(e) = self.extract_file(&tess, id, force).await {
                        debug!("Metadata extraction for {}/{} stopped: {:#}", tess, id, e);
                    }
                }
            }
        }
    }

    /// The ffmpeg thumbnail (when HexDB made none and ffmpeg can) and the OCR
    /// text (images, and PDFs with little text of their own) for one file.
    async fn with_tools(
        &self,
        job: ToolJob,
        thumbnail_px: Option<u32>,
        thumbnail: Option<Result<Option<crate::extract::thumbnail::Thumbnail>>>,
        extracted: &mut crate::extract::Extracted,
    ) -> Option<Result<Option<crate::extract::thumbnail::Thumbnail>>> {
        let mut thumbnail = thumbnail;
        let made = matches!(thumbnail, Some(Ok(Some(_))));
        if let (Some(px), Some(ffmpeg), false) = (thumbnail_px.or_else(|| self.config.files.thumbnails.then_some(self.config.files.thumbnail_px.clamp(32, 2048))), crate::tools::ffmpeg(), made) {
            if let Some(input) = job.ffmpeg_input().await {
                match input {
                    Ok((bytes, format, rotation, grid)) => match crate::tools::ffmpeg_thumbnail(ffmpeg, bytes, format, rotation, grid, px, TOOL_TIMEOUT).await {
                        Ok(Some(t)) => {
                            extracted.extractors.push("ffmpeg".into());
                            thumbnail = Some(Ok(Some(t)));
                        }
                        Ok(None) => {}
                        Err(e) => extracted.errors.push(format!("thumbnail: {}", crate::extract::truncate_text(&format!("{:#}", e), 300))),
                    },
                    Err(e) => extracted.errors.push(format!("thumbnail: {}", crate::extract::truncate_text(&format!("{:#}", e), 300))),
                }
            }
        }
        if let Some(tesseract) = crate::tools::tesseract() {
            let had = extracted.meta.get("text").and_then(Value::as_str).map_or(0, |t| t.trim().len());
            match job.ocr(tesseract, had, self.config.files.ocr_pages.clamp(1, 500) as usize).await {
                Ok(Some((text, pages))) => {
                    let room = (self.config.files.text_kb as usize) * 1024;
                    let text = crate::extract::truncate_text(&text, room).to_string();
                    extracted.extractors.push("ocr".into());
                    extracted.meta.insert(
                        "ocr".into(),
                        json!({ "engine": "tesseract", "version": tesseract.version, "languages": crate::tools::ocr_languages(), "pages": pages, "chars": text.chars().count() }),
                    );
                    extracted.meta.insert("text".into(), Value::String(text));
                }
                Ok(None) => {}
                Err(e) => extracted.errors.push(format!("ocr: {}", crate::extract::truncate_text(&format!("{:#}", e), 300))),
            }
        }
        thumbnail
    }

    /// Extract one file's metadata and store it on its document.
    async fn extract_file(&self, tess: &str, id: Ulid, force: bool) -> Result<()> {
        let key = DocKey::new(tess, id);
        let (Some(doc), _) = self.read_latest(&key).await? else { return Ok(()) };
        let map = as_map(&doc);
        if !force && !Self::needs_extraction(&map) {
            return Ok(());
        }
        let sha256 = map.get("sha256").cloned().unwrap_or(Value::Null);
        let name = map.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        let content_type = map.get("content_type").and_then(Value::as_str).unwrap_or("application/octet-stream").to_string();
        let auto_ai_tasks = self.auto_ai_tasks_for(tess, &content_type);
        let manifest_id = map
            .get("content")
            .and_then(|c| c.get("manifest"))
            .and_then(Value::as_str)
            .and_then(blobs::parse_chunk_id)
            .ok_or_else(|| anyhow!("no content reference"))?;
        // The parsers read this hex's copy, so all of it must be here first. A file whose content
        // no hex can give now is left as it is: what an earlier extraction found stays.
        self.sync_manifest(manifest_id).await?;
        let manifest = Manifest::decode(&self.read_file_chunk(manifest_id).await?)?;
        let unreadable: Arc<std::sync::atomic::AtomicBool> = Default::default();
        let limits = crate::extract::Limits {
            max_read_bytes: self.config.files.extract_max_mb.max(1) * 1024 * 1024,
            timeout: Duration::from_secs(self.config.files.extract_timeout_seconds.max(1)),
            max_text_bytes: (self.config.files.text_kb as usize) * 1024,
        };
        let store = self.blobs.clone();
        // A thumbnail the AI chose for this content is kept.
        let mut kept_thumbnail = Self::kept_ai_thumbnail(&map);
        if let Some(chunk) = kept_thumbnail.as_ref().and_then(|_| thumbnail_of(&map)) {
            // Unless no hex has it any more: then it's made again.
            if self.read_file_chunk(chunk).await.is_err() {
                kept_thumbnail = None;
            }
        }
        let thumbnail_px = (kept_thumbnail.is_none() && self.config.files.thumbnails && crate::extract::thumbnail::supported(&content_type, &name))
            .then_some(self.config.files.thumbnail_px.clamp(32, 2048));
        let file_type = content_type.clone();
        let (tool_store, tool_manifest, tool_name) = (store.clone(), manifest.chunks.clone(), name.clone());
        let source = BlobSource::new(store, &manifest).reporting(&unreadable);
        // Parsed in the sandbox worker when it's on (see crate::extract::sandbox).
        let work = tokio::task::spawn_blocking(move || {
            crate::extract::sandbox::extract(Box::new(source), &name, &content_type, &limits, thumbnail_px)
        });
        // The source stops reading at its deadline and the sandbox kills a stuck
        // worker; this is the last backstop (a stuck in-process parser).
        let (mut extracted, thumbnail) = match tokio::time::timeout(limits.timeout * 4 + Duration::from_secs(10), work).await {
            Ok(Ok(done)) => done,
            Ok(Err(e)) => (crate::extract::Extracted { errors: vec![format!("extraction failed: {}", e)], ..Default::default() }, None),
            Err(_) => (crate::extract::Extracted { errors: vec!["extraction took too long".into()], ..Default::default() }, None),
        };
        // What HexDB can't do itself, ffmpeg and Tesseract do when they're installed (see crate::tools).
        let thumbnail = self
            .with_tools(ToolJob { store: tool_store, chunks: tool_manifest, name: tool_name, content_type: file_type.clone(), limits, unreadable: unreadable.clone() }, thumbnail_px, thumbnail, &mut extracted)
            .await;
        if unreadable.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(EngineError::Unavailable("The file's content can't all be read on this hex, so what was known about it is kept.".into()).into());
        }
        let mut pins = Pins::new(self.blobs.clone());
        let mut thumbnail_field = kept_thumbnail;
        match thumbnail {
            Some(Ok(Some(thumb))) => {
                let (back, stored) = self.put_chunk(pins, thumb.bytes, false).await?;
                pins = back;
                thumbnail_field = Some(json!({ "chunk": blobs::chunk_hex(&stored.id), "width": thumb.width, "height": thumb.height, "content_type": thumb.content_type }));
                let store = self.blobs.clone();
                tokio::task::spawn_blocking(move || store.sync()).await.map_err(|e| anyhow!("{}", e))??;
            }
            Some(Ok(None)) | None => {}
            Some(Err(e)) => extracted.errors.push(format!("thumbnail: {}", crate::extract::truncate_text(&format!("{:#}", e), 300))),
        }
        let mut status = extracted.status();
        status["status"] = json!("done");
        status["sha256"] = sha256.clone();
        if thumbnail_field.is_some() {
            if let Some(list) = status["extractors"].as_array_mut() {
                list.push(json!("thumbnail"));
            }
        }

        for _ in 0..MAX_WRITE_RETRIES {
            let (Some(current), seq) = self.read_latest(&key).await? else { return Ok(()) };
            let mut map = as_map(&current);
            if map.get("sha256") != Some(&sha256) {
                // New content arrived meanwhile; its own job will run.
                return Ok(());
            }
            map.insert("meta".into(), Value::Object(extracted.meta.clone()));
            map.insert("extract".into(), status.clone());
            match &thumbnail_field {
                Some(thumb) => map.insert("thumbnail".into(), thumb.clone()),
                None => map.remove("thumbnail"),
            };
            let doc = document(tess, id, map, current.ttl);
            let items = vec![BatchItem { key: key.clone(), op: WalOp::Put(doc), expected_seq: Some(seq) }];
            if files::as_internal(self.commit(items)).await? {
                drop(pins);
                self.queue_ai_after_extraction(tess, id, auto_ai_tasks);
                return Ok(());
            }
        }
        Err(anyhow!("the file kept changing"))
    }

    /// Verify every shard in the chunk store and repair what can be repaired; on the Overseer,
    /// also look for missing thumbnails now (`drop_lost`: see [`Self::repair_thumbnails`]).
    pub async fn scrub_files(&self, drop_lost: bool) -> Result<ScrubReport> {
        if drop_lost && !self.is_writable() {
            return Err(invalid("drop_lost_thumbnails changes files, so send it to the Overseer (on a split lattice, each partition's)."));
        }
        let store = self.blobs.clone();
        let (mut report, lost) = tokio::task::spawn_blocking(move || store.scrub()).await.map_err(|e| anyhow!("{}", e))?;
        // What can't be rebuilt here comes from another hex.
        for id in lost {
            if self.fetch_chunk(id).await.is_ok() {
                report.unrecoverable -= 1;
                report.repaired_from_peers += 1;
            }
        }
        if report.corrupt_shards > 0 {
            warn!(
                "🧽 Scrub: {} chunk(s), {} bad fragment(s), {} repaired, {} unrecoverable.",
                report.chunks, report.corrupt_shards, report.repaired_shards, report.unrecoverable
            );
        }
        if self.is_writable() {
            let thumbnails = self.repair_thumbnails(drop_lost).await?;
            report.thumbnails_copied = thumbnails.copied;
            report.thumbnails_queued = thumbnails.queued;
            report.thumbnails_dropped = thumbnails.dropped;
            report.thumbnails_missing = thumbnails.missing;
        }
        Ok(report)
    }

    /// The manifests and thumbnails every file document on this hex references
    /// (current, earlier versions, trashed, unfinished uploads, quarantined).
    async fn file_references(&self) -> Result<(HashSet<ChunkId>, HashSet<ChunkId>)> {
        let mut manifests = HashSet::new();
        let mut thumbnails = HashSet::new();
        let holders: Vec<String> = self
            .tessellation_details()
            .into_iter()
            .filter(|(name, info)| info.is_files() || name == TRASH_TESSELLATION || name == UPLOADS_TESSELLATION || name == QUARANTINE_TESSELLATION || name == approvals::APPROVALS_TESSELLATION)
            .map(|(name, _)| name)
            .collect();
        for tess in holders {
            let mut after = None;
            loop {
                let page = self.list_documents(&tess, after, 1000).await?;
                for doc in &page.documents {
                    let map = as_map(doc);
                    manifests.extend(manifests_of(&map));
                    thumbnails.extend(thumbnail_of(&map));
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        Ok((manifests, thumbnails))
    }

    /// How many chunks the file documents on this hex reference that this hex doesn't
    /// hold (a manifest that's missing counts once: its chunks can't be listed).
    /// The caller holds `file_gc_lock`, so nothing it finds present goes away.
    pub(crate) async fn missing_file_chunks(&self) -> Result<usize> {
        let (manifests, thumbnails) = self.file_references().await?;
        let mut missing = thumbnails.iter().filter(|t| !self.blobs.contains(t)).count();
        for manifest in manifests {
            if !self.blobs.contains(&manifest) {
                missing += 1;
                continue;
            }
            let bytes = self.read_file_chunk(manifest).await.map_err(|e| anyhow!("Can't read a file's chunk list: {:#}", e))?;
            missing += Manifest::decode(&bytes)?.chunks.iter().filter(|(id, _)| !self.blobs.contains(id)).count();
        }
        Ok(missing)
    }

    /// Read every chunk the file documents reference from this hex's own store (never another
    /// hex), each authenticated as it's decrypted: how many were read, and what failed.
    pub(crate) async fn check_file_chunks(&self) -> (usize, Vec<String>) {
        let (mut read, mut errors) = (0, Vec::new());
        let (manifests, thumbnails) = match self.file_references().await {
            Ok(refs) => refs,
            Err(e) => return (0, vec![format!("the file documents can't be listed: {:#}", e)]),
        };
        let mut chunks: Vec<ChunkId> = thumbnails.into_iter().collect();
        for manifest in manifests {
            match self.read_local_chunk(manifest).await.and_then(|bytes| Manifest::decode(&bytes)) {
                Ok(m) => {
                    read += 1;
                    chunks.extend(m.chunks.into_iter().map(|(id, _)| id));
                }
                Err(e) => errors.push(format!("a file's chunk list {}: {:#}", hex::encode(manifest), e)),
            }
        }
        chunks.sort();
        chunks.dedup();
        for chunk in chunks {
            match self.read_local_chunk(chunk).await {
                Ok(_) => read += 1,
                Err(e) => errors.push(format!("chunk {}: {:#}", hex::encode(chunk), e)),
            }
        }
        (read, errors)
    }

    /// Remove chunks no file document (current, earlier version or trashed) references.
    pub async fn collect_file_garbage(&self) -> Result<SweepReport> {
        let _gc = self.file_gc_lock.lock().await;
        // While a sealed pack isn't shipped for point-in-time restore yet, its chunks may be
        // needed by a restore to an earlier moment: the next pass ships it, then this runs.
        if self.packs_unshipped() {
            debug!("🧹 Files: garbage collection waits until every sealed pack is shipped for point-in-time restore.");
            return Ok(SweepReport::default());
        }
        let mark = self.blobs.begin_mark();
        let (manifests, thumbnails) = self.file_references().await?;
        let mut live: HashSet<ChunkId> = thumbnails;
        for manifest in manifests {
            live.insert(manifest);
            if !self.blobs.contains(&manifest) {
                // Not on this hex (yet): nothing here to keep.
                continue;
            }
            let bytes = self.read_file_chunk(manifest).await.map_err(|e| anyhow!("Garbage collection stopped: {:#}", e))?;
            live.extend(Manifest::decode(&bytes)?.chunks.into_iter().map(|(id, _)| id));
        }
        let store = self.blobs.clone();
        let report = tokio::task::spawn_blocking(move || store.sweep(&live, mark)).await.map_err(|e| anyhow!("{}", e))??;
        if report.chunks_removed > 0 || report.packs_deleted > 0 || report.chunks_reencrypted > 0 {
            info!(
                "🧹 Files: removed {} unreferenced chunk(s), re-encrypted {}, rewrote {} pack(s), deleted {} ({} MB freed).",
                report.chunks_removed,
                report.chunks_reencrypted,
                report.packs_rewritten,
                report.packs_deleted,
                report.bytes_freed / (1024 * 1024)
            );
        }
        Ok(report)
    }
}

/// Infected uploads, kept on the hex that scanned them (the Overseer): never
/// replicated (see `replica::LOCAL_ONLY_TESSELLATIONS`) and never downloadable.
pub const QUARANTINE_TESSELLATION: &str = "_quarantine";

/// An infected upload on its way to quarantine.
struct Quarantined<'a> {
    tess: &'a str,
    path: &'a str,
    name: &'a str,
    size: u64,
    sha256: &'a str,
    content_type: &'a str,
    content: &'a Value,
    report: &'a crate::scan::ScanReport,
}

impl HexDBEngine {
    /// Scan a stored file's content (read back from its chunks) with `scanner`.
    async fn scan_content(&self, scanner: &crate::scan::Scanner, manifest: &Manifest, size: u64) -> Result<crate::scan::ScanReport> {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let store = self.blobs.clone();
        let ids: Vec<ChunkId> = manifest.chunks.iter().map(|(id, _)| *id).collect();
        let reader = tokio::task::spawn_blocking(move || {
            for id in ids {
                let piece = store.get(&id).map_err(|e| std::io::Error::other(format!("{:#}", e)));
                let failed = piece.is_err();
                // The scanner stopped reading (a verdict before the end): stop too.
                if tx.blocking_send(piece).is_err() || failed {
                    break;
                }
            }
        });
        let report = scanner.scan(size, rx).await;
        let _ = reader.await;
        report.map_err(|e| {
            EngineError::ScannerUnavailable(format!("The malware scanner can't check files right now, so the upload wasn't stored; try again shortly. ({})", e)).into()
        })
    }

    /// Keep an infected upload in quarantine, audited; returns the error the upload answers with.
    async fn quarantine(&self, q: Quarantined<'_>) -> anyhow::Error {
        let found: Vec<String> = q.report.detections.iter().map(|d| format!("{} ({})", d.name, d.engine)).collect();
        let login = caller_login();
        let id = Ulid::generate();
        let map = json!({
            "tessellation": q.tess, "path": q.path, "name": q.name, "size": q.size, "sha256": q.sha256,
            "content_type": q.content_type, "content": q.content, "uploaded_by": login, "uploaded_at": now_text(),
            "scan": q.report,
        });
        let Value::Object(map) = map else { unreachable!() };
        let stored = async {
            self.ensure_system_tessellation(QUARANTINE_TESSELLATION)?;
            let doc = document(QUARANTINE_TESSELLATION, id, map, None);
            self.commit(vec![BatchItem { key: DocKey::new(QUARANTINE_TESSELLATION, id), op: WalOp::Put(doc), expected_seq: None }]).await
        }
        .await;
        if let Err(e) = stored {
            return e.context("The upload is infected, and quarantining it failed");
        }
        warn!("🦠 Quarantined '{}{}' in '{}' uploaded by {}: {}.", q.path, q.name, q.tess, login, found.join(", "));
        self.audit(&login, "file.quarantined", &format!("{}{}", q.path, q.name), json!({ "tessellation": q.tess, "id": id.to_string(), "detections": q.report.detections, "sha256": q.sha256 }))
            .await;
        EngineError::Quarantined(format!(
            "'{}' was not stored: it matched {}. It's quarantined (ID {}); an administrator can review it.",
            q.name,
            found.join(", "),
            id
        ))
        .into()
    }

    /// Quarantined files, newest first.
    pub async fn quarantined_files(&self) -> Result<Vec<Value>> {
        if !self.tessellation_exists(QUARANTINE_TESSELLATION) {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let page = self.list_documents(QUARANTINE_TESSELLATION, after, 1000).await?;
            out.extend(page.documents.iter().map(Document::to_api_json));
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        out.reverse();
        Ok(out)
    }

    async fn quarantined_file(&self, id: &str) -> Result<(Document, u64)> {
        let missing = || EngineError::NotFound(format!("No quarantined file '{}'.", id));
        let ulid = Ulid::from_string(id).map_err(|_| missing())?;
        if !self.tessellation_exists(QUARANTINE_TESSELLATION) {
            return Err(missing().into());
        }
        let (doc, seq) = self.read_latest(&DocKey::new(QUARANTINE_TESSELLATION, ulid)).await.map_err(|_| missing())?;
        Ok((doc.ok_or_else(missing)?, seq))
    }

    /// Release a quarantined file (a false positive) into its tessellation, as a
    /// normal file (or a new version), by an administrator. Audited.
    pub async fn release_quarantined(&self, id: &str, by: &str) -> Result<UploadResult> {
        let (doc, seq) = self.quarantined_file(id).await?;
        let map = as_map(&doc);
        let text = |key: &str| map.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let tess = text("tessellation");
        self.files_tessellation(&tess)?;
        let manifest_id = map.get("content").and_then(|c| c.get("manifest")).and_then(Value::as_str).and_then(blobs::parse_chunk_id).ok_or_else(|| anyhow!("The quarantined file has no content."))?;
        let manifest = Manifest::decode(&self.read_file_chunk(manifest_id).await?)?;
        let compressed = map.get("content").and_then(|c| c.get("compressed")).and_then(Value::as_bool).unwrap_or(false);
        let staged = Staged { manifest, size: map.get("size").and_then(Value::as_u64).unwrap_or(0), sha256: text("sha256"), content_type: text("content_type"), compressed };
        let mut scan = map.get("scan").cloned().unwrap_or(Value::Null);
        if let Value::Object(scan) = &mut scan {
            scan.insert("released_by".into(), json!(by));
            scan.insert("released_at".into(), json!(now_text()));
        }
        let result = self.commit_file(&tess, &text("path"), &text("name"), &UploadOptions::default(), staged, Pins::new(self.blobs.clone()), Some(scan), None).await?;
        self.remove_quarantined(&doc, seq).await?;
        warn!("🦠 Released quarantined '{}{}' into '{}' ({}).", text("path"), text("name"), tess, by);
        self.audit(by, "file.released", &format!("{}{}", text("path"), text("name")), json!({ "tessellation": tess, "quarantine_id": id, "id": result.document.id.to_string(), "detections": map.get("scan").and_then(|s| s.get("detections")) })).await;
        Ok(result)
    }

    /// Delete a quarantined file for good (its content goes with the next garbage collection). Audited.
    pub async fn delete_quarantined(&self, id: &str, by: &str) -> Result<()> {
        let (doc, seq) = self.quarantined_file(id).await?;
        let map = as_map(&doc);
        self.remove_quarantined(&doc, seq).await?;
        let name = format!("{}{}", map.get("path").and_then(Value::as_str).unwrap_or_default(), map.get("name").and_then(Value::as_str).unwrap_or_default());
        self.audit(by, "file.quarantine_deleted", &name, json!({ "tessellation": map.get("tessellation"), "quarantine_id": id, "detections": map.get("scan").and_then(|s| s.get("detections")) })).await;
        Ok(())
    }

    async fn remove_quarantined(&self, doc: &Document, seq: u64) -> Result<()> {
        let item = BatchItem { key: DocKey::new(QUARANTINE_TESSELLATION, doc.id), op: WalOp::Delete { tessellation: QUARANTINE_TESSELLATION.into(), id: doc.id }, expected_seq: Some(seq) };
        if !self.commit(vec![item]).await? {
            return Err(EngineError::Conflict("The quarantined file was changed meanwhile; try again.".into()).into());
        }
        Ok(())
    }

    /// The scanner's state for `/status` (reaches clamd): None when scanning is off.
    pub async fn scan_status(&self) -> Option<Value> {
        let scanner = self.current_scanner()?;
        let quarantined = if self.tessellation_exists(QUARANTINE_TESSELLATION) { self.tessellation_stats(QUARANTINE_TESSELLATION).await.document_count } else { 0 };
        let rescan = self.rescan.lock().unwrap().clone();
        Some(json!({
            "enabled": self.active_scanner().is_some(),
            "engines": scanner.engines().await,
            "warning": scanner.warning(),
            "quarantined": quarantined,
            "rescan": rescan,
        }))
    }

    /// This hex's scanner, with the lattice's shared ClamAV if it has one (`files.clamav_address`).
    pub(crate) fn current_scanner(&self) -> Option<Arc<crate::scan::Scanner>> {
        let own = self.scanner.clone()?;
        let value = self.config_value("files.clamav_address");
        let address = value.as_str().unwrap_or_default();
        let mut shared = self.shared_scanner.lock().unwrap();
        if address.is_empty() {
            *shared = None;
            return Some(own);
        }
        if let Some((_, scanner)) = shared.as_ref().filter(|(a, _)| a == address) {
            return Some(scanner.clone());
        }
        match own.with_clamav(address) {
            Ok(scanner) => {
                let scanner = Arc::new(scanner);
                *shared = Some((address.to_string(), scanner.clone()));
                Some(scanner)
            }
            // Saving checks the address, so this doesn't happen; keep scanning if it does.
            Err(e) => {
                warn!("⚠️ files.clamav_address: {:#}", e);
                Some(own)
            }
        }
    }

    /// Ask a ClamAV for its version and signatures: the one at `address`, or the one in use.
    /// Err if it can't be reached; Invalid if the address isn't one or there's none.
    pub async fn test_clamav(&self, address: Option<&str>) -> Result<String> {
        let scanner = self.scanner.clone().ok_or_else(|| invalid("Malware scanning is off on this hex (files.scan.enabled = false in its config file)."))?;
        let scanner = match address.map(str::trim).filter(|a| !a.is_empty()) {
            Some(address) => {
                let checked = crate::lattice_config::definition("files.clamav_address").map(|def| crate::lattice_config::validate(def, &json!(address)));
                Arc::new(scanner.with_clamav(checked.transpose()?.as_ref().and_then(Value::as_str).unwrap_or(address))?)
            }
            None => self.current_scanner().unwrap_or(scanner),
        };
        match scanner.clamd().await {
            Some(clamd) => clamd.version().await,
            None => Err(invalid("No ClamAV is set up, and none was found on this machine.")),
        }
    }

    /// The scanner, unless the lattice has scanning turned off (`files.scanning`).
    pub(crate) fn active_scanner(&self) -> Option<Arc<crate::scan::Scanner>> {
        self.current_scanner().filter(|_| self.config_value("files.scanning") != json!(false))
    }

    /// Uploads are refused when this hex has them turned off (`files.uploads`).
    fn ensure_uploads(&self) -> Result<()> {
        if self.config.files.uploads {
            return Ok(());
        }
        Err(EngineError::Forbidden("File uploads are turned off on this lattice (files.uploads = false).".into()).into())
    }

    /// Start a rescan of every stored file now (an administrator asked).
    pub fn request_rescan(&self) -> Result<()> {
        if self.scanner.is_none() {
            return Err(invalid("Malware scanning is off (files.scan.enabled = false)."));
        }
        if self.active_scanner().is_none() {
            return Err(invalid("Malware scanning is turned off for the lattice (files.scanning)."));
        }
        self.rescan.lock().unwrap().requested = true;
        self.rescan_now.notify_one();
        Ok(())
    }

    /// Scan every stored file's current version again; quarantine what's found.
    /// Resumes from `progress.position` if a pass was interrupted.
    async fn rescan_pass(&self, scanner: &crate::scan::Scanner, fingerprint: &str) -> Result<()> {
        let max = self.config.files.scan.max_size_mb.saturating_mul(1024 * 1024);
        let mut holders: Vec<String> = self.tessellation_details().into_iter().filter(|(_, info)| info.is_files()).map(|(name, _)| name).collect();
        holders.sort();
        let resume = self.rescan.lock().unwrap().position.clone();
        let start = resume.as_ref().map(|(tess, _)| tess.clone());
        for tess in holders.into_iter().filter(|t| start.as_ref().is_none_or(|s| t >= s)) {
            let mut after = resume.as_ref().filter(|(t, _)| *t == tess).and_then(|(_, id)| Ulid::from_string(id).ok());
            loop {
                if !self.is_writable() {
                    // No longer the Overseer: its successor scans.
                    return Ok(());
                }
                let page = self.list_documents(&tess, after, 100).await?;
                for doc in &page.documents {
                    let map = as_map(doc);
                    let size = map.get("size").and_then(Value::as_u64).unwrap_or(0);
                    let manifest_id = map.get("content").and_then(|c| c.get("manifest")).and_then(Value::as_str).and_then(blobs::parse_chunk_id);
                    if let (Some(manifest_id), true) = (manifest_id, size <= max) {
                        let manifest = Manifest::decode(&self.read_file_chunk(manifest_id).await?)?;
                        let report = self.scan_content(scanner, &manifest, size).await?;
                        if report.is_infected() {
                            self.quarantine_stored(&tess, doc, &map, &report).await?;
                            self.rescan.lock().unwrap().found += 1;
                        }
                    }
                    {
                        let mut progress = self.rescan.lock().unwrap();
                        progress.scanned += 1;
                        progress.position = Some((tess.clone(), doc.id.to_string()));
                    }
                    // Background work: leave room for uploads.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        let mut progress = self.rescan.lock().unwrap();
        progress.position = None;
        progress.fingerprint = Some(fingerprint.to_string());
        progress.finished_at = Some(now_text());
        Ok(())
    }

    /// Move a stored file a rescan flagged into quarantine: one commit takes it out
    /// of its tessellation (which replicates, so every hex drops it) and keeps it here.
    async fn quarantine_stored(&self, tess: &str, doc: &Document, map: &Map<String, Value>, report: &crate::scan::ScanReport) -> Result<()> {
        let (_, seq) = self.read_latest(&DocKey::new(tess, doc.id)).await?;
        let text = |key: &str| map.get(key).cloned().unwrap_or(Value::Null);
        let id = Ulid::generate();
        let record = json!({
            "tessellation": tess, "path": text("path"), "name": text("name"), "size": text("size"), "sha256": text("sha256"),
            "content_type": text("content_type"), "content": text("content"), "uploaded_by": text("uploaded_by"), "uploaded_at": text("uploaded_at"),
            "scan": report, "rescan": true, "document_id": doc.id.to_string(),
        });
        let Value::Object(record) = record else { unreachable!() };
        self.ensure_system_tessellation(QUARANTINE_TESSELLATION)?;
        let items = vec![
            BatchItem { key: DocKey::new(QUARANTINE_TESSELLATION, id), op: WalOp::Put(document(QUARANTINE_TESSELLATION, id, record, None)), expected_seq: None },
            BatchItem { key: DocKey::new(tess, doc.id), op: WalOp::Delete { tessellation: tess.to_string(), id: doc.id }, expected_seq: Some(seq) },
        ];
        if !self.commit(items).await? {
            // Changed meanwhile: the next pass looks at it again.
            return Ok(());
        }
        let name = format!("{}{}", text("path").as_str().unwrap_or_default(), text("name").as_str().unwrap_or_default());
        let found: Vec<String> = report.detections.iter().map(|d| format!("{} ({})", d.name, d.engine)).collect();
        warn!("🦠 A rescan quarantined '{}' in '{}': {}.", name, tess, found.join(", "));
        self.audit("system", "file.quarantined", &name, json!({ "tessellation": tess, "id": id.to_string(), "document_id": doc.id.to_string(), "detections": report.detections, "rescan": true }))
            .await;
        Ok(())
    }
}

/// How rescans of stored files are going (`/status` `storage.scan.rescan`). The
/// fingerprint and finish time are kept in the data directory across restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RescanProgress {
    /// What the last finished pass scanned with (see `Scanner::fingerprint`).
    pub fingerprint: Option<String>,
    pub finished_at: Option<String>,
    #[serde(skip_deserializing)]
    pub running: bool,
    #[serde(skip_deserializing)]
    pub started_at: Option<String>,
    /// Files scanned and found in the current (or last) pass.
    #[serde(skip_deserializing)]
    pub scanned: u64,
    #[serde(skip_deserializing)]
    pub found: u64,
    #[serde(skip_deserializing)]
    pub error: Option<String>,
    /// Where an interrupted pass resumes: (tessellation, last document ID).
    #[serde(skip)]
    pub position: Option<(String, String)>,
    #[serde(skip)]
    pub requested: bool,
}

const RESCAN_FILE: &str = "rescan.json";

/// Rescan stored files on the Overseer when the signatures or rules have changed
/// (at most every `files.scan.rescan_hours`), or when an administrator asks.
pub fn spawn_rescan_task(engine: Arc<HexDBEngine>, shutdown_rx: tokio::sync::watch::Receiver<()>) {
    if engine.scanner.is_none() {
        return;
    }
    let path = engine.config.storage_dir().join(RESCAN_FILE);
    if let Ok(saved) = std::fs::read(&path).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<RescanProgress>(&b)?)) {
        *engine.rescan.lock().unwrap() = saved;
    }
    crate::tasks::supervise("rescans", shutdown_rx.clone(), move || {
        let (engine, path, mut shutdown_rx) = (engine.clone(), path.clone(), shutdown_rx.clone());
        async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = engine.rescan_now.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(600)) => {}
                }
                let hours = engine.config.files.scan.rescan_hours;
                let (requested, last, finished_at, interrupted) = {
                    let p = engine.rescan.lock().unwrap();
                    (p.requested, p.fingerprint.clone(), p.finished_at.clone(), p.position.is_some())
                };
                if !engine.is_writable() || (!requested && hours == 0) {
                    continue;
                }
                let Some(scanner) = engine.active_scanner() else { continue };
                let Some(fingerprint) = scanner.fingerprint().await else { continue };
                let age_ok = finished_at
                    .as_deref()
                    .and_then(crate::clock::parse_rfc3339)
                    .is_none_or(|t| jiff::Timestamp::now().duration_since(t) >= jiff::SignedDuration::from_secs((hours as i64).saturating_mul(3600)));
                if !(requested || interrupted || (last.as_deref() != Some(fingerprint.as_str()) && age_ok)) {
                    continue;
                }
                {
                    let mut p = engine.rescan.lock().unwrap();
                    p.requested = false;
                    p.running = true;
                    p.error = None;
                    if !interrupted {
                        p.started_at = Some(now_text());
                        p.scanned = 0;
                        p.found = 0;
                    }
                }
                info!("🛡️ Rescanning stored files ({}).", fingerprint);
                let result = engine.rescan_pass(&scanner, &fingerprint).await;
                let snapshot = {
                    let mut p = engine.rescan.lock().unwrap();
                    p.running = false;
                    if let Err(e) = &result {
                        // The scanner went away, say: the pass resumes on the next round.
                        p.error = Some(format!("{:#}", e));
                    }
                    p.clone()
                };
                match &result {
                    Ok(()) => info!("🛡️ Rescan finished: {} file(s) scanned, {} quarantined.", snapshot.scanned, snapshot.found),
                    Err(e) => warn!("⚠️ Rescan paused: {:#}", e),
                }
                if let Ok(bytes) = serde_json::to_vec(&snapshot) {
                    let _ = std::fs::write(&path, bytes);
                }
            }
        }
    });
}

/// Keep a file document's system fields as stored, and check name and path.
fn restore_system_fields(doc: &mut Document, previous: &Document) -> Result<()> {
    for field in SYSTEM_FIELDS {
        match previous.data.get(*field) {
            Some(value) => doc.data.insert(field.to_string(), value.clone()),
            None => doc.data.remove(*field),
        };
    }
    let text = |d: &Document, key: &str| d.data.get(key).map(|v| v.to_json()).and_then(|v| v.as_str().map(String::from));
    let name = match text(doc, "name") {
        Some(name) => name,
        None if doc.data.contains_key("name") => return Err(invalid("A file's name must be a string.")),
        None => text(previous, "name").unwrap_or_default(),
    };
    files::validate_name(&name)?;
    let path = match text(doc, "path") {
        Some(path) => files::normalize_path(&path)?,
        None if doc.data.contains_key("path") => return Err(invalid("A file's path must be a string.")),
        None => text(previous, "path").unwrap_or_else(|| "/".into()),
    };
    doc.data.insert("name".into(), crate::document::FieldValue::from_json(&json!(name)));
    doc.data.insert("path".into(), crate::document::FieldValue::from_json(&json!(path)));
    Ok(())
}

/// How long Tesseract may take on one page, and ffmpeg on one thumbnail.
const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest picture or video start handed to ffmpeg or Tesseract whole.
const TOOL_INPUT_MAX: u64 = 64 * 1024 * 1024;
/// The start of a streamable video (Matroska, WebM, AVI, MPEG-TS...) handed to ffmpeg.
const VIDEO_HEAD: usize = 32 * 1024 * 1024;
/// A PDF with less text than this of its own is read with OCR.
const SCANNED_TEXT_BELOW: usize = 200;
/// Longer side of a PDF page rendered for OCR (about 200 dpi for A4 or Letter).
const OCR_PAGE_PX: u32 = 2200;

const HEIF_TYPES: &[&str] = &["image/heic", "image/heif", "image/heic-sequence", "image/heif-sequence", "image/avif"];
const STREAMED_VIDEO: &[&str] = &[
    "video/webm",
    "video/x-matroska",
    "video/x-msvideo",
    "video/avi",
    "video/mp2t",
    "video/mpeg",
    "video/x-flv",
    "video/ogg",
    "video/x-ms-wmv",
    "video/x-ms-asf",
];
const OCR_IMAGES: &[&str] = &["image/jpeg", "image/png", "image/tiff", "image/bmp", "image/x-ms-bmp", "image/gif", "image/webp"];

/// What ffmpeg reads: the bytes, their format (when it can't tell), quarter turns, and a photo's grid.
type FfmpegInput = (Vec<u8>, Option<&'static str>, u32, Option<crate::extract::video::Grid>);

/// One file, for the external tools.
struct ToolJob {
    store: Arc<blobs::BlobStore>,
    chunks: Vec<(blobs::ChunkId, u32)>,
    name: String,
    content_type: String,
    limits: crate::extract::Limits,
    unreadable: Arc<std::sync::atomic::AtomicBool>,
}

impl ToolJob {
    fn source(&self) -> BlobSource {
        BlobSource::new(self.store.clone(), &Manifest { chunks: self.chunks.clone() }).reporting(&self.unreadable)
    }

    fn ext(&self) -> String {
        self.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
    }

    /// The first `max` bytes (all of them for a smaller file), off the async runtime.
    async fn head(&self, max: usize) -> Result<Vec<u8>> {
        let source = self.source();
        let limits = crate::extract::Limits { max_read_bytes: TOOL_INPUT_MAX, ..self.limits };
        tokio::task::spawn_blocking(move || {
            let mut source = crate::extract::Source::new(Box::new(source), &limits);
            Ok(source.head(max)?)
        })
        .await
        .map_err(|e| anyhow!("{}", e))?
    }

    fn len(&self) -> u64 {
        self.chunks.iter().map(|(_, l)| *l as u64).sum()
    }

    /// The coded picture the parser finds: a video keyframe, or (`heif`) a HEIC photo's tiles.
    async fn coded(&self, heif: bool) -> Option<Result<FfmpegInput>> {
        let source = self.source();
        let limits = crate::extract::Limits { max_read_bytes: TOOL_INPUT_MAX, ..self.limits };
        let found = tokio::task::spawn_blocking(move || crate::extract::sandbox::video_stream(Box::new(source), &limits, heif)).await;
        match found {
            Ok(Ok(Some(frame))) => Some(Ok((frame.data, Some(frame.format), frame.rotation, frame.grid))),
            Ok(Ok(None)) => None,
            Ok(Err(e)) => Some(Err(e)),
            Err(e) => Some(Err(anyhow!("{}", e))),
        }
    }

    /// What ffmpeg should read for this file's thumbnail, if anything.
    async fn ffmpeg_input(&self) -> Option<Result<FfmpegInput>> {
        let t = self.content_type.as_str();
        if HEIF_TYPES.contains(&t) || matches!(self.ext().as_str(), "heic" | "heif" | "avif") {
            // HEIC: its tiles, found by the parser (ffmpeg can't assemble a grid from a pipe).
            // Otherwise (AVIF, an untiled HEIF the parser doesn't know) the whole file.
            if let Some(found) = self.coded(true).await {
                return Some(found);
            }
            if self.len() > TOOL_INPUT_MAX {
                return None;
            }
            return Some(self.head(TOOL_INPUT_MAX as usize).await.map(|b| (b, None, 0, None)));
        }
        if crate::extract::video::TYPES.contains(&t) {
            // HEVC, AV1 and VP9 in MP4/QuickTime: one keyframe, found by the parser (H.264 is decoded there already).
            return self.coded(false).await;
        }
        if STREAMED_VIDEO.contains(&t) || matches!(self.ext().as_str(), "mkv" | "webm" | "avi" | "ts" | "m2ts" | "mpg" | "mpeg" | "flv" | "ogv" | "wmv") {
            return Some(self.head(VIDEO_HEAD).await.map(|b| (b, None, 0, None)));
        }
        None
    }

    /// OCR text, and the pages read (1 for an image), when there's any worth keeping.
    /// `had`: the length of the text extraction already found.
    async fn ocr(&self, tesseract: &crate::tools::Tool, had: usize, max_pages: usize) -> Result<Option<(String, usize)>> {
        let t = self.content_type.as_str();
        let pages: Vec<Vec<u8>> = if OCR_IMAGES.contains(&t) && self.len() <= TOOL_INPUT_MAX {
            vec![self.head(TOOL_INPUT_MAX as usize).await?]
        } else if t == "application/pdf" && had < SCANNED_TEXT_BELOW {
            let source = self.source();
            let limits = self.limits;
            let rendered = tokio::task::spawn_blocking(move || crate::extract::sandbox::pdf_pages(Box::new(source), max_pages, OCR_PAGE_PX, &limits))
                .await
                .map_err(|e| anyhow!("{}", e))??;
            rendered.into_iter().map(|p| p.bytes).collect()
        } else {
            return Ok(None);
        };
        let count = pages.len();
        let mut text = String::new();
        for page in pages {
            let read = crate::tools::tidy(&crate::tools::ocr(tesseract, page, TOOL_TIMEOUT).await?);
            if !read.is_empty() {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&read);
            }
        }
        Ok(crate::tools::worth_keeping(&text).then_some((text, count)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thumbnail no hex has any more (its chunk is gone from the store) is made again from
    /// the file's content; a trashed file's is made again once the file is restored.
    #[tokio::test]
    async fn thumbnails_lost_everywhere_are_made_again() {
        let (engine, dir) = crate::engine::test_engine_with(|c| c.files.extract = true).await;
        engine.create_tessellation("media", "files").unwrap();
        let mut photo = Vec::new();
        image::RgbImage::from_fn(800, 600, |x, y| image::Rgb([(x / 4) as u8, (y / 3) as u8, 90]))
            .write_to(&mut std::io::Cursor::new(&mut photo), image::ImageFormat::Png)
            .unwrap();
        let body = futures::stream::iter([Ok::<_, String>(photo)]);
        let id = engine.store_file("media", "a/photo.png", UploadOptions::default(), body).await.unwrap().document.id;
        engine.extract_file("media", id, true).await.unwrap();
        let text = id.to_string();
        let (made, _, _) = engine.file_thumbnail("media", &text).await.unwrap();
        assert_eq!(engine.repair_thumbnails(false).await.unwrap(), ThumbnailRepair::default());

        let lose = || async {
            let (manifests, thumbnails) = engine.file_references().await.unwrap();
            assert_eq!(thumbnails.len(), 1);
            let mut live = manifests.clone();
            for m in manifests {
                live.extend(Manifest::decode(&engine.read_local_chunk(m).await.unwrap()).unwrap().chunks.into_iter().map(|(id, _)| id));
            }
            let mark = engine.blobs.begin_mark();
            engine.blobs.sweep(&live, mark).unwrap();
            assert_eq!(engine.missing_file_chunks().await.unwrap(), 1);
        };
        // The jobs the queue holds, run here (no extraction task runs in this test).
        let mut rx = engine.extract_queue.rx.lock().unwrap().take().unwrap();

        lose().await;
        assert!(engine.file_thumbnail("media", &text).await.is_err());
        while rx.try_recv().is_ok() {}
        assert_eq!(engine.repair_thumbnails(false).await.unwrap(), ThumbnailRepair { queued: 1, ..Default::default() });
        let (tess, job, force) = rx.try_recv().unwrap();
        engine.extract_file(&tess, job, force).await.unwrap();
        assert_eq!(engine.file_thumbnail("media", &text).await.unwrap().0, made);
        assert_eq!(engine.missing_file_chunks().await.unwrap(), 0);

        // In the trash: the lost thumbnail is forgotten, so backups complete, and restoring queues it.
        engine.delete_document("media", &text, None).await.unwrap();
        lose().await;
        assert_eq!(engine.repair_thumbnails(false).await.unwrap(), ThumbnailRepair { dropped: 1, ..Default::default() });
        assert_eq!(engine.missing_file_chunks().await.unwrap(), 0);
        engine.restore_file("media", &text, None, None).await.unwrap();
        let (tess, job, force) = rx.try_recv().unwrap();
        engine.extract_file(&tess, job, force).await.unwrap();
        assert_eq!(engine.file_thumbnail("media", &text).await.unwrap().0, made);

        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Extracting a file again while its content can't be read changes nothing: the text,
    /// metadata and thumbnail from before are all that's known about it.
    #[tokio::test]
    async fn extraction_without_the_content_keeps_what_was_found() {
        let (engine, dir) = crate::engine::test_engine_with(|c| c.files.extract = true).await;
        engine.create_tessellation("media", "files").unwrap();
        let body = futures::stream::iter([Ok::<_, String>(b"The glacier lagoon at dusk.".repeat(50))]);
        let id = engine.store_file("media", "a/notes.txt", UploadOptions::default(), body).await.unwrap().document.id;
        engine.extract_file("media", id, true).await.unwrap();
        let key = DocKey::new("media", id);
        let (before, seq) = engine.read_latest(&key).await.unwrap();
        let before = before.unwrap().data_json();
        assert!(before["meta"]["text"].as_str().unwrap().contains("glacier lagoon"), "{}", before);

        // The manifest is here, the content isn't.
        let (manifests, thumbnails) = engine.file_references().await.unwrap();
        let live: HashSet<ChunkId> = manifests.union(&thumbnails).copied().collect();
        let mark = engine.blobs.begin_mark();
        engine.blobs.sweep(&live, mark).unwrap();
        assert!(engine.missing_file_chunks().await.unwrap() > 0);
        assert!(engine.extract_file("media", id, true).await.is_err());
        let (after, after_seq) = engine.read_latest(&key).await.unwrap();
        assert_eq!((after.unwrap().data_json(), after_seq), (before, seq));

        // Content that turns out unreadable while it's parsed is reported.
        let manifest = Manifest::decode(&engine.read_local_chunk(*manifests.iter().next().unwrap()).await.unwrap()).unwrap();
        let unreadable = Default::default();
        let mut source = BlobSource::new(engine.blobs.clone(), &manifest).reporting(&unreadable);
        assert!(crate::extract::ByteSource::read_at(&mut source, 0, &mut [0; 8]).is_err());
        assert!(unreadable.load(std::sync::atomic::Ordering::Relaxed));

        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// With extraction off, a thumbnail no hex has keeps lattice backups waiting until an
    /// operator drops it; nothing is read from the file, and it's made again once extraction
    /// is on. Not dropped while a hex that may have it is away.
    #[tokio::test]
    async fn with_extraction_off_an_operator_drops_lost_thumbnails_so_backups_complete() {
        use crate::engine::backup::BackupScope;
        use crate::network::discovery::{LatticeMember, PeerHex, ROLE_HARVESTER};
        let backups = std::env::temp_dir().join(format!("hexdb-thumbnail-backups-{}", Ulid::generate()));
        let (engine, dir) = crate::engine::test_engine_with(|c| {
            c.files.extract = false;
            c.storage.backup_path = backups.to_string_lossy().into_owned();
        })
        .await;
        engine.create_tessellation("media", "files").unwrap();
        let mut photo = Vec::new();
        image::RgbImage::from_fn(800, 600, |x, y| image::Rgb([(x / 4) as u8, (y / 3) as u8, 90]))
            .write_to(&mut std::io::Cursor::new(&mut photo), image::ImageFormat::Png)
            .unwrap();
        let mut ids = Vec::new();
        for name in ["a/kept.png", "a/trashed.png"] {
            // Different bytes per file, so different thumbnails: one pixel row more or less.
            let mut bytes = Vec::new();
            image::load_from_memory(&photo).unwrap().crop_imm(0, 0, 800, 600 - 50 * ids.len() as u32).write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
            let body = futures::stream::iter([Ok::<_, String>(bytes)]);
            let id = engine.store_file("media", name, UploadOptions::default(), body).await.unwrap().document.id;
            // Made while extraction was still on.
            engine.extract_file("media", id, true).await.unwrap();
            ids.push(id);
        }
        let (kept, trashed) = (ids[0].to_string(), ids[1].to_string());
        engine.delete_document("media", &trashed, None).await.unwrap();
        let whole = engine.backup_with(Some("whole"), BackupScope::Lattice, None).await.unwrap();
        assert!(whole.complete);

        // Every copy of both thumbnails is lost.
        let (manifests, thumbnails) = engine.file_references().await.unwrap();
        assert_eq!(thumbnails.len(), 2);
        let mut live = manifests.clone();
        for m in manifests {
            live.extend(Manifest::decode(&engine.read_local_chunk(m).await.unwrap()).unwrap().chunks.into_iter().map(|(id, _)| id));
        }
        let mark = engine.blobs.begin_mark();
        engine.blobs.sweep(&live, mark).unwrap();

        // A lattice backup is refused; one of this hex alone says what it lacks.
        let refused = engine.backup_with(Some("refused"), BackupScope::Lattice, None).await.unwrap_err();
        assert!(matches!(refused.downcast_ref::<EngineError>(), Some(EngineError::Unavailable(_))), "{refused:#}");
        assert!(refused.to_string().contains("2 chunk(s)"), "{refused:#}");
        assert!(!backups.join("refused").exists());
        let partial = engine.backup_with(Some("partial"), BackupScope::Hex, None).await.unwrap();
        assert_eq!((partial.complete, partial.missing_file_chunks), (false, 2));

        // The regular check changes nothing, and queues nothing: extraction is off.
        let missing = ThumbnailRepair { missing: 2, ..Default::default() };
        assert_eq!(engine.repair_thumbnails(false).await.unwrap(), missing);
        assert!(engine.extract_queue.rx.lock().unwrap().as_mut().unwrap().try_recv().is_err());
        assert_eq!(engine.scrub_files(false).await.unwrap().thumbnails_missing, 2);

        // A hex that's away may have them: not dropped, even when asked.
        let hex: PeerHex = serde_json::from_value(json!({
            "id": Ulid::generate().to_string(), "name": "Away", "role": ROLE_HARVESTER, "lattice": "l", "ip": "127.0.0.1:1", "ram_mb": 1024, "disk_mb": 1024
        }))
        .unwrap();
        engine.peers.lock().await.push(LatticeMember { hex, last_seen: crate::clock::UtcTime::now(), status: "lost".into(), missed: 9 });
        assert_eq!(engine.repair_thumbnails(true).await.unwrap(), missing);
        assert_eq!(engine.missing_file_chunks().await.unwrap(), 2);
        engine.peers.lock().await.clear();

        // Asked with no hex left that could have them: dropped, and backups complete again.
        let report = engine.scrub_files(true).await.unwrap();
        assert_eq!((report.thumbnails_dropped, report.thumbnails_missing), (2, 0));
        let doc = as_map(&engine.get_document("media", &kept).await.unwrap().unwrap());
        assert!(!doc.contains_key("thumbnail"), "{doc:?}");
        assert_eq!(doc["extract"]["status"], "pending");
        assert_eq!(doc["meta"]["width"], 800, "what was read earlier stays");
        let after = engine.backup_with(Some("after"), BackupScope::Lattice, None).await.unwrap();
        assert_eq!((after.complete, after.missing_file_chunks), (true, 0));

        // What turning extraction on does with a pending file (see `catch_up_extraction`).
        assert!(HexDBEngine::needs_extraction(&doc));
        engine.extract_file("media", ids[0], false).await.unwrap();
        assert!(engine.file_thumbnail("media", &kept).await.is_ok());

        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(backups).unwrap();
    }
}
