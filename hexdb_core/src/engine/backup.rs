// HexDB Core Engine: online backups
//
// A backup is a consistent copy of the data directory as of one sequence
// number, taken while the hex keeps serving reads and writes:
//
//   1. The flush lock is held for the whole backup, so no flush, compaction
//      swap or tessellation drop changes the set of SSTables and WAL segments.
//   2. Under the state lock, the backup's sequence number is fixed, the WAL is
//      rotated (every write up to that number lands in a closed segment), and
//      the catalog is captured.
//   3. The SSTables (immutable once written) are hard-linked into the backup,
//      or copied when the backup is on another file system; the closed WAL
//      segments and the encrypted metadata files are copied.
//   4. File content: sealed pack files are hard-linked (or copied) into
//      `blobs/vertex-<n>/`, and each vertex's active pack is copied up to its
//      current length. Chunks are durable before the documents that use them
//      commit, and file garbage collection is held off for the whole backup, so
//      every chunk present when the backup starts is still there to copy.
//   5. Coverage: the backup records whether it holds the whole lattice (an
//      Overseer not rebuilding, or a replica keeping every slice and caught up)
//      and how many chunks its file documents reference that this hex lacks (a
//      replica's file content can lag). A lattice backup (the default scope)
//      refuses to run unless both are complete; the API forwards it to the
//      Overseer from a hex that isn't. A hex backup records them and runs anyway.
//      A split lattice's lattice backup is one part per partition, all at one
//      cut (see `cuts::backup_at_cut`).
//
// Restoring is starting a hex on the backup folder (with the same encryption
// keys): recovery replays the copied WAL segments on top of the SSTables, as
// after a crash at the backup's sequence number. The backup's catalog gets a
// new history ID, so replicas and plugins never mistake a restored copy for
// the original's change history (they take a full sync / start at its end).
//
// Backups are written to `storage.backup_path` (default: `backups` next to the
// data directory) as `<name>/`, built in `<name>.partial/` and renamed when
// complete. Hard links share disk blocks with the live data: copy backups off
// the machine to protect against disk loss.

use super::HexDBEngine;
use crate::{catalog::Catalog, wal};
use anyhow::{Context, Result};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tracing::info;

/// Files kept beside the data that a backup carries (all encrypted).
const METADATA_FILES: &[&str] = &["settings.hxe", "metrics-history.hxe", "query-stats.hxe"];
/// Describes a backup (plaintext; no names or data).
pub const BACKUP_MANIFEST: &str = "backup.json";

/// What a backup must cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupScope {
    /// The whole lattice's data: refused on a hex that doesn't hold all of it.
    Lattice,
    /// Whatever this hex holds (a sliced replica's part, say).
    Hex,
    /// One partition's part of a split lattice's backup at a cut, on that partition's
    /// Overseer (see `backup_at_cut`).
    Partition,
}

impl BackupScope {
    pub fn as_str(self) -> &'static str {
        match self {
            BackupScope::Lattice => "lattice",
            BackupScope::Hex => "hex",
            BackupScope::Partition => "partition",
        }
    }
}

/// The cut a split lattice's backup was taken at, in each part's `backup.json`.
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct BackupCut {
    pub id: String,
    /// This part's partition, and how many partitions the lattice had.
    pub partition: u32,
    pub partitions: u32,
    /// The partition map's epoch on this hex when it fixed its position.
    pub epoch: u64,
    /// Every part: its partition, the hex that took it, and its position. In the answer to the
    /// backup request and in partition 0's part's manifest (`hexdb restore-map` reads it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<BackupPart>,
}

/// One partition's part of a backup at a cut.
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct BackupPart {
    pub partition: u32,
    pub hex: String,
    pub sequence: u64,
}

/// A part of a backup at a cut: the backup tells `pinned` its sequence once its position is
/// fixed and checked, while the cut's hold is in place; the copying goes on after that.
pub(crate) struct PartOfCut<'a> {
    pub(crate) cut: ulid::Ulid,
    pub(crate) pinned: &'a mut Option<tokio::sync::oneshot::Sender<std::result::Result<u64, String>>>,
}

/// What a backup wrote.
#[derive(Debug, Clone, Serialize)]
pub struct BackupInfo {
    pub name: String,
    pub path: String,
    /// Every write up to this sequence number is in the backup.
    pub sequence: u64,
    pub created: i64,
    pub files: usize,
    /// Files hard-linked rather than copied (SSTables on the same file system).
    pub linked: usize,
    pub bytes: u64,
    pub millis: u64,
    /// The hex's role when the backup fixed its position.
    pub role: String,
    /// How many of the 64 slices of user data the hex held.
    pub slices: u32,
    /// True if the backup holds the whole lattice's data up to `sequence`: an Overseer
    /// not rebuilding, or a replica keeping every slice and caught up. A sliced or
    /// lagging replica's backup is only part of it (see `crate::slicing`).
    pub complete: bool,
    /// `lattice` or `hex` (see `BackupScope`).
    pub scope: String,
    /// Chunks the backed-up file documents reference that weren't on this hex
    /// (always 0 in a lattice backup; it refuses to run otherwise).
    pub missing_file_chunks: usize,
    /// When the backup took its catalog (epoch milliseconds): point-in-time restore applies
    /// catalog changes from then on (see `continuous`).
    #[serde(skip)]
    pub catalog_at: i64,
    /// A split lattice's backup: the cut its parts were taken at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<BackupCut>,
}

/// Every file of a backup and its length (sealed: the paths carry tessellation names), so a
/// check can tell a missing or truncated file from one the backup never had.
pub const BACKUP_CONTENTS: &str = "contents.hxe";

#[derive(Default)]
pub(crate) struct CopyStats {
    pub(crate) files: usize,
    pub(crate) linked: usize,
    pub(crate) bytes: u64,
    /// Each file written, relative to the backup folder ('/'-separated), and its length.
    pub(crate) contents: std::collections::BTreeMap<String, u64>,
}

impl CopyStats {
    /// Note a file written to `to` (inside `root`) with `len` bytes.
    fn note(&mut self, root: &Path, to: &Path, len: u64) {
        let rel = to.strip_prefix(root).unwrap_or(to).components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
        self.contents.insert(rel, len);
        self.files += 1;
        self.bytes += len;
    }

    /// Hard-link `from` to `to`, or copy it if linking isn't possible.
    fn link_or_copy(&mut self, root: &Path, from: &Path, to: &Path) -> Result<()> {
        let bytes = fs::metadata(from).with_context(|| format!("can't read {}", from.display()))?.len();
        if fs::hard_link(from, to).is_ok() {
            self.linked += 1;
        } else {
            fs::copy(from, to).with_context(|| format!("can't copy {}", from.display()))?;
        }
        self.note(root, to, bytes);
        Ok(())
    }

    fn copy(&mut self, root: &Path, from: &Path, to: &Path) -> Result<()> {
        let bytes = fs::copy(from, to).with_context(|| format!("can't copy {}", from.display()))?;
        self.note(root, to, bytes);
        Ok(())
    }

    /// Copy the first `len` bytes of a file that's still being appended to.
    fn copy_prefix(&mut self, root: &Path, from: &Path, to: &Path, len: u64) -> Result<()> {
        use std::io::Read;
        let mut source = fs::File::open(from).with_context(|| format!("can't read {}", from.display()))?.take(len);
        let mut dest = fs::File::create(to).with_context(|| format!("can't write {}", to.display()))?;
        let bytes = std::io::copy(&mut source, &mut dest)?;
        dest.sync_all()?;
        self.note(root, to, bytes);
        Ok(())
    }
}

pub(crate) fn invalid(message: String) -> anyhow::Error {
    crate::engine::EngineError::Invalid(message).into()
}

/// Everything a backup copies, owned so it can run on the blocking pool.
struct CopyJob {
    catalog: Catalog,
    keys: std::sync::Arc<crate::crypt::KeyRing>,
    storage_dir: PathBuf,
    wal_dir: PathBuf,
    new_segment: u64,
    tables: Vec<(String, PathBuf)>,
    partial: PathBuf,
    dest: PathBuf,
    root: PathBuf,
    manifest: serde_json::Value,
    blobs: std::sync::Arc<crate::blobs::BlobStore>,
}

impl CopyJob {
    fn run(mut self) -> Result<CopyStats> {
        let mut stats = CopyStats::default();
        let root = self.partial.clone();
        // A new history: the restored copy diverges from the original.
        self.catalog.save(&self.partial, &self.keys)?;
        let catalog = Catalog::path(&self.partial);
        stats.note(&root, &catalog, fs::metadata(&catalog)?.len());

        // Closed WAL segments hold every write after the SSTables up to the backup's sequence.
        for (first, path) in wal::list_segments(&self.wal_dir)? {
            if first < self.new_segment {
                stats.copy(&root, &path, &self.partial.join("wal").join(path.file_name().unwrap()))?;
            }
        }
        for (tess, path) in &self.tables {
            let dir = self.partial.join(tess);
            fs::create_dir_all(&dir).with_context(|| format!("can't create {}", dir.display()))?;
            stats.link_or_copy(&root, path, &dir.join(path.file_name().unwrap()))?;
        }

        // Index snapshots (written only by flushes, which are held off) and metadata.
        let indexes = self.storage_dir.join("indexes");
        if indexes.is_dir() {
            for tess in fs::read_dir(&indexes)? {
                let tess = tess?.path();
                if !tess.is_dir() {
                    continue;
                }
                let to = self.partial.join("indexes").join(tess.file_name().unwrap());
                fs::create_dir_all(&to)?;
                for file in fs::read_dir(&tess)? {
                    let file = file?.path();
                    if file.is_file() {
                        stats.copy(&root, &file, &to.join(file.file_name().unwrap()))?;
                    }
                }
            }
        }
        for file in METADATA_FILES {
            let from = self.storage_dir.join(file);
            if from.is_file() {
                stats.copy(&root, &from, &self.partial.join(file))?;
            }
        }

        // File content, in the default layout (a restored hex finds it there).
        let blobs = self.partial.join("blobs");
        self.blobs.with_snapshot(|packs| -> Result<()> {
            for (v, path, len, active) in packs {
                let dir = blobs.join(format!("vertex-{}", v));
                fs::create_dir_all(&dir).with_context(|| format!("can't create {}", dir.display()))?;
                let to = dir.join(path.file_name().unwrap());
                if *active {
                    stats.copy_prefix(&root, path, &to, *len)?;
                } else {
                    stats.link_or_copy(&root, path, &to)?;
                }
            }
            Ok(())
        })?;

        crate::crypt::write_sealed_file(&self.partial.join(BACKUP_CONTENTS), &self.keys, &serde_json::to_vec(&stats.contents)?)?;
        self.manifest["files"] = serde_json::json!(stats.files);
        self.manifest["bytes"] = serde_json::json!(stats.bytes);
        fs::write(self.partial.join(BACKUP_MANIFEST), serde_json::to_vec_pretty(&self.manifest)?)?;
        wal::sync_dir(&self.partial);
        fs::rename(&self.partial, &self.dest).with_context(|| format!("can't move the backup into {}", self.dest.display()))?;
        wal::sync_dir(&self.root);
        Ok(stats)
    }
}

/// Backup names: letters, digits, `-` and `_`.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 100 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl HexDBEngine {
    /// Whether this data was restored or cloned and hasn't recorded its delivery hold yet
    /// (see `crate::integrations`): the first start records it, then clears this mark.
    pub fn is_outbound_dispatch_held(&self) -> bool {
        self.catalog.lock().unwrap().outbound_dispatch_held
    }

    /// Clear the restored copy's mark once its delivery hold is in its data.
    pub(crate) fn clear_outbound_dispatch_hold(&self) -> Result<()> {
        let mut catalog = self.catalog.lock().unwrap();
        if catalog.outbound_dispatch_held {
            let mut updated = catalog.clone();
            updated.outbound_dispatch_held = false;
            self.save_catalog(&updated)?;
            *catalog = updated;
        }
        Ok(())
    }

    /// The folder backups are written to.
    pub fn backup_dir(&self) -> PathBuf {
        self.config.backup_dir()
    }

    /// How many of the 64 slices this hex holds, and whether it holds the whole
    /// lattice's documents: an Overseer not rebuilding, or a replica keeping every
    /// slice and caught up. (File content is checked separately, by a backup.)
    pub fn backup_coverage(&self) -> (u32, bool) {
        // A partitioned lattice's data is spread over its partitions: no one hex holds it all.
        let partitioned = !self.partition_map().is_single();
        let r = self.replication.lock().unwrap();
        let complete = !self.is_oracle()
            && !partitioned
            && if self.is_writable() {
                r.rebuilding.is_none()
            } else {
                r.state == "streaming" && r.slices_held == crate::slicing::ALL_SLICES && r.lag() == 0
            };
        (crate::slicing::count(r.slices_held), complete)
    }

    /// Write a consistent backup of this hex's data (see the module comment). A lattice
    /// backup of a split lattice is taken at a cut, one part per partition (`backup_at_cut`).
    pub async fn backup(&self, name: Option<&str>, scope: BackupScope) -> Result<BackupInfo> {
        match scope {
            BackupScope::Lattice if !self.partition_map().is_single() => self.backup_at_cut(name).await,
            BackupScope::Partition => Err(invalid("A partition's part is taken only as part of a lattice backup at a cut.".into())),
            _ => self.backup_with(name, scope, None).await,
        }
    }

    pub(crate) async fn backup_with(&self, name: Option<&str>, scope: BackupScope, mut part: Option<PartOfCut<'_>>) -> Result<BackupInfo> {
        let started = std::time::Instant::now();
        let root = self.backup_dir();
        if root.starts_with(&self.storage_dir) {
            return Err(invalid(format!("storage.backup_path must be outside the data directory ({}).", self.storage_dir.display())));
        }
        let _flush = self.flush_lock.lock().await;
        let _gc = self.file_gc_lock.lock().await;

        // Fix the backup's position: rotate the WAL and capture the catalog.
        let (sequence, rotation, mut catalog, catalog_at) = {
            let state = self.state.lock().await;
            let rotation = self.wal.rotate(state.next_seq).await?;
            let catalog: Catalog = self.catalog.lock().unwrap().clone();
            (state.next_seq.saturating_sub(1), rotation, catalog, jiff::Timestamp::now().as_millisecond())
        };
        // What the backup covers, at that position.
        let role = self.role();
        let (slices, mut documents_complete) = self.backup_coverage();
        let map = self.partition_map();
        if scope == BackupScope::Partition {
            // The part holds its whole partition: an Overseer not rebuilding.
            documents_complete = self.is_writable() && self.replication.lock().unwrap().rebuilding.is_none();
            if !documents_complete {
                return Err(crate::engine::EngineError::Unavailable(format!("This {} isn't its partition's Overseer with all of its data right now, so it can't take the partition's part.", role)).into());
            }
        }
        if scope == BackupScope::Lattice && !documents_complete {
            return Err(crate::engine::EngineError::Unavailable(format!(
                "This {} doesn't hold the whole lattice right now ({} of 64 slices, or not caught up), so it can't take a lattice backup. Send it to the Overseer, or ask for scope=hex.",
                role, slices
            ))
            .into());
        }
        let missing_file_chunks = self.missing_file_chunks().await?;
        if scope != BackupScope::Hex && missing_file_chunks > 0 {
            return Err(crate::engine::EngineError::Unavailable(format!(
                "{} chunk(s) of file content aren't on this hex yet, so a lattice backup here would miss them. Try again shortly; POST /scrub says whether they are thumbnails no hex has.",
                missing_file_chunks
            ))
            .into());
        }
        let complete = documents_complete && missing_file_chunks == 0;
        let new_segment = rotation
            .await
            .map_err(|_| anyhow::anyhow!("WAL writer stopped during the backup"))?
            .map_err(|e| anyhow::anyhow!("WAL rotation failed: {}", e))?;

        let created = jiff::Timestamp::now().as_millisecond();
        let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) if valid_name(n) => n.to_string(),
            Some(_) => return Err(invalid("A backup name may only contain letters, digits, '-' and '_' (up to 100).".into())),
            None => format!("hexdb-{}-{}", crate::clock::format(jiff::Timestamp::now(), "%Y%m%d-%H%M%S"), sequence),
        };
        let dest = root.join(&name);
        if dest.exists() {
            return Err(crate::engine::EngineError::Conflict(format!("A backup named '{}' already exists.", name)).into());
        }
        let partial = root.join(format!("{}.partial", name));
        if partial.exists() {
            fs::remove_dir_all(&partial).with_context(|| format!("can't clear {}", partial.display()))?;
        }
        fs::create_dir_all(partial.join("wal")).with_context(|| format!("can't create {}", partial.display()))?;
        let cut = part.as_ref().map(|p| BackupCut {
            id: p.cut.to_string(),
            partition: self.my_partition().unwrap_or(0),
            partitions: map.partitions.len() as u32,
            epoch: map.epoch,
            parts: Vec::new(),
        });
        // Fixed and checked: the cut's hold can be released while the copy goes on.
        if let Some(pinned) = part.as_mut().and_then(|p| p.pinned.take()) {
            let _ = pinned.send(Ok(sequence));
        }

        // The copying runs on the blocking pool; compaction stays held off.
        let (_compaction, tables) = self.sst.hold_tables().await;
        catalog.history_id = ulid::Ulid::generate().to_string();
        catalog.outbound_dispatch_held = true;
        let job = CopyJob {
            catalog,
            keys: self.keys.clone(),
            storage_dir: self.storage_dir.clone(),
            wal_dir: self.wal_dir.clone(),
            new_segment,
            tables,
            partial: partial.clone(),
            dest: dest.clone(),
            root: root.clone(),
            blobs: self.blobs.clone(),
            manifest: serde_json::json!({
                "format": 1,
                "created": created,
                "sequence": sequence,
                "hex": self.id.to_string(),
                "version": self.version,
                "role": role,
                "slices": slices,
                "complete": complete,
                "scope": scope.as_str(),
                "missing_file_chunks": missing_file_chunks,
                "cut": cut,
            }),
        };
        let result = tokio::task::spawn_blocking(move || job.run())
            .await
            .map_err(|e| anyhow::anyhow!("the backup task failed: {}", e))
            .and_then(|r| r)
            .map(|stats| BackupInfo {
                name: name.clone(),
                path: dest.display().to_string(),
                sequence,
                created,
                files: stats.files,
                linked: stats.linked,
                bytes: stats.bytes,
                millis: started.elapsed().as_millis() as u64,
                role: role.clone(),
                slices,
                complete,
                scope: scope.as_str().to_string(),
                missing_file_chunks,
                catalog_at,
                cut,
            });

        match result {
            Ok(info) => {
                info!(
                    "📦 Backed up {} file(s) ({} linked, {} bytes) up to sequence {} to {} in {} ms.",
                    info.files, info.linked, info.bytes, info.sequence, info.path, info.millis
                );
                if !info.complete {
                    info!(
                        "📦 That backup holds only this {}'s part of the lattice ({} of 64 slices; {} file chunk(s) missing): take a lattice backup for all of it.",
                        info.role, info.slices, info.missing_file_chunks
                    );
                }
                Ok(info)
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&partial);
                Err(e.context("The backup failed"))
            }
        }
    }

    /// Backups in the backup folder, newest first (from their manifests).
    pub fn list_backups(&self) -> Result<Vec<serde_json::Value>> {
        let root = self.backup_dir();
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let mut list = Vec::new();
        for entry in fs::read_dir(&root)? {
            let path = entry?.path();
            let Ok(text) = fs::read_to_string(path.join(BACKUP_MANIFEST)) else { continue };
            let Ok(mut manifest) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
            manifest["name"] = serde_json::json!(path.file_name().and_then(|n| n.to_str()).unwrap_or_default());
            manifest["path"] = serde_json::json!(path.display().to_string());
            list.push(manifest);
        }
        list.sort_by_key(|m| std::cmp::Reverse(m["created"].as_i64().unwrap_or(0)));
        Ok(list)
    }
}
