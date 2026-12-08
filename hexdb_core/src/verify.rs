// HexDB Core: verified recovery (design/verified-recovery.md)
//
// A backup or a point-in-time history is proven only by restoring it. These
// checks open one as a hex, offline, on a scratch copy (recovery writes: it
// replays the WAL, flushes and may compact), read everything back, compare it
// with what the backup says it holds, and delete the copy whatever happened.
//
// They're meant to run in their own process (`hexdb verify-backup`, which the
// restore drill also runs): an engine keeps some state per process, and a
// serving hex must not share it with a second engine.

use crate::config::HexConfig;
use crate::crypt::KeyRing;
use crate::engine::backup::{BACKUP_CONTENTS, BACKUP_MANIFEST};
use crate::engine::verify::{ContentCheck, MAX_ERRORS};
use crate::engine::{HexDBEngine, HexIdentity};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;


/// The outcome of a check.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VerifyReport {
    /// True only when everything matched and read back.
    pub ok: bool,
    /// `backup` or `history`.
    pub kind: String,
    /// The backup folder, or the store prefix and moment.
    pub source: String,
    /// The sequence number the backup says it holds everything up to (backups).
    pub expected_sequence: Option<u64>,
    /// Files the backup's sealed list names, if it has one (backups made by 2.8 and later).
    pub files_listed: Option<usize>,
    /// What was read back. Its `failures` and `errors` include the problems found before
    /// opening it (missing or changed files, the sequence recovery reached).
    #[serde(flatten)]
    pub content: ContentCheck,
    pub millis: u64,
}

impl VerifyReport {
    fn new(kind: &str, source: String) -> Self {
        VerifyReport { ok: false, kind: kind.into(), source, expected_sequence: None, files_listed: None, content: ContentCheck::default(), millis: 0 }
    }

    fn problem(&mut self, message: String) {
        self.content.fail(message);
    }

    /// Take what reading found, keeping the problems noted before it (listed first).
    fn read(&mut self, mut content: ContentCheck) {
        let before = std::mem::take(&mut self.content);
        content.failures += before.failures;
        let mut errors = before.errors;
        errors.extend(content.errors);
        errors.truncate(MAX_ERRORS);
        content.errors = errors;
        self.content = content;
    }

    fn finish(mut self, started: std::time::Instant) -> Self {
        self.ok = self.content.failures == 0;
        self.millis = started.elapsed().as_millis() as u64;
        self
    }
}

/// Check a backup folder: its files against its sealed list, then a restore of a copy of it.
pub async fn verify_backup(backup: &Path, config: &HexConfig, keys: Arc<KeyRing>) -> Result<VerifyReport> {
    let started = std::time::Instant::now();
    let mut report = VerifyReport::new("backup", backup.display().to_string());
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(backup.join(BACKUP_MANIFEST)).with_context(|| format!("{} isn't a backup (no {})", backup.display(), BACKUP_MANIFEST))?)?;
    report.expected_sequence = manifest["sequence"].as_u64();
    if manifest["complete"].as_bool() == Some(false) {
        report.source.push_str(" (holds only one hex's part of the lattice)");
    }
    if let Some(cut) = manifest["cut"]["id"].as_str() {
        report.source.push_str(&format!(
            " (partition {}'s part, of {}, of a lattice backup at cut {}: the other parts are on the other partitions' Overseers)",
            manifest["cut"]["partition"], manifest["cut"]["partitions"], cut
        ));
    }

    // Every file the backup wrote is there, at its length.
    let listed: Option<BTreeMap<String, u64>> = match crate::crypt::read_sealed_file(&backup.join(BACKUP_CONTENTS), &keys)? {
        Some(bytes) => Some(serde_json::from_slice(&bytes).context("the backup's list of files is corrupt")?),
        None => None,
    };
    if let Some(listed) = &listed {
        report.files_listed = Some(listed.len());
        for (rel, len) in listed {
            match std::fs::metadata(backup.join(rel)) {
                Ok(meta) if meta.len() == *len => {}
                Ok(meta) => report.problem(format!("{} is {} bytes; the backup wrote {}", rel, meta.len(), len)),
                Err(_) => report.problem(format!("{} is missing", rel)),
            }
        }
        for rel in data_files(backup)? {
            if !listed.contains_key(&rel) {
                report.problem(format!("{} wasn't written by the backup", rel));
            }
        }
    }

    // A copy, opened as a hex.
    let scratch = scratch_beside(backup)?;
    let copied = copy_for_check(backup, &scratch);
    let content = match copied {
        Ok(()) => open_and_read(&scratch, config, keys).await,
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_dir_all(&scratch);
    match content {
        Ok(content) => {
            if let Some(expected) = report.expected_sequence.filter(|e| *e != content.sequence) {
                report.problem(format!("recovery reached sequence {}; the backup holds everything up to {}", content.sequence, expected));
            }
            report.read(content);
        }
        Err(e) => report.problem(format!("the copy doesn't open as a hex: {:#}", e)),
    }
    Ok(report.finish(started))
}

/// Check a folder `hexdb restore` just rebuilt, in place (it's a fresh folder: recovery may write to it).
pub async fn verify_restored(folder: &Path, source: String, config: &HexConfig, keys: Arc<KeyRing>) -> Result<VerifyReport> {
    let started = std::time::Instant::now();
    let mut report = VerifyReport::new("history", source);
    match open_and_read(folder, config, keys).await {
        Ok(content) => report.read(content),
        Err(e) => report.problem(format!("the restored folder doesn't open as a hex: {:#}", e)),
    }
    Ok(report.finish(started))
}

/// Open `folder` as an offline hex with the lattice's keys, read everything, and shut it down.
async fn open_and_read(folder: &Path, config: &HexConfig, keys: Arc<KeyRing>) -> Result<ContentCheck> {
    let mut config = config.clone();
    config.storage.path = folder.to_string_lossy().into_owned();
    let identity = HexIdentity { id: ulid::Ulid::generate(), name: "verify".into(), hex_type: crate::network::discovery::ROLE_OVERSEER.into() };
    let engine = HexDBEngine::open(config, identity, keys).await?;
    let content = engine.check_contents().await;
    engine.shutdown().await?;
    Ok(content)
}

/// An empty scratch folder next to `backup`, named so it's never listed as a backup.
fn scratch_beside(backup: &Path) -> Result<PathBuf> {
    let name = backup.file_name().and_then(|n| n.to_str()).context("the backup folder has no name")?;
    let scratch = backup.with_file_name(format!(".{}.verifying-{}", name, ulid::Ulid::generate().to_string().to_ascii_lowercase()));
    std::fs::create_dir_all(&scratch).with_context(|| format!("can't create {}", scratch.display()))?;
    Ok(scratch)
}

/// The backup's data files ('/'-separated, relative), without its manifest and list.
fn data_files(root: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("can't list {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let rel = path.strip_prefix(root).unwrap_or(&path).components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            if rel != BACKUP_MANIFEST && rel != BACKUP_CONTENTS {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Copy a backup's data files into `scratch`. SSTables are hard-linked when possible: nothing
/// writes into one (compaction writes new ones and deletes the old), so the copy's recovery can't
/// change the backup. Everything else (WAL segments, which recovery may cut; packs, which may be
/// appended to) is copied.
fn copy_for_check(backup: &Path, scratch: &Path) -> Result<()> {
    for rel in data_files(backup)? {
        let from = backup.join(&rel);
        let to = scratch.join(&rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("can't create {}", parent.display()))?;
        }
        let sstable = from.extension().is_some_and(|e| e == "hxs");
        if !(sstable && std::fs::hard_link(&from, &to).is_ok()) {
            std::fs::copy(&from, &to).with_context(|| format!("can't copy {}", from.display()))?;
        }
    }
    if !scratch.join(crate::catalog::CATALOG_FILE).is_file() {
        bail!("the backup has no catalog");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A backup holding 50 flushed documents (SSTables) and 5 more in the WAL.
    async fn backed_up() -> (HexConfig, Arc<KeyRing>, PathBuf, PathBuf) {
        let (engine, dir) = crate::engine::test_engine().await;
        for i in 0..50 {
            engine.insert_json("orders", json!({ "n": i }), None).await.unwrap();
        }
        engine.flush().await.unwrap();
        for i in 0..5 {
            engine.insert_json("orders", json!({ "n": 100 + i }), None).await.unwrap();
        }
        let info = engine.backup(Some("b"), crate::engine::backup::BackupScope::Lattice).await.unwrap();
        let config = engine.config.clone();
        engine.shutdown().await.unwrap();
        (config, Arc::new(KeyRing::new(&[7u8; 32], &[])), PathBuf::from(info.path), dir)
    }

    fn files_of(backup: &Path) -> Vec<(String, u64)> {
        let mut all: Vec<(String, u64)> = data_files(backup).unwrap().into_iter().map(|rel| { let len = std::fs::metadata(backup.join(&rel)).unwrap().len(); (rel, len) }).collect();
        all.sort();
        all
    }

    fn first_with(backup: &Path, ending: &str) -> PathBuf {
        backup.join(data_files(backup).unwrap().into_iter().find(|rel| rel.ends_with(ending)).unwrap_or_else(|| panic!("no {} file", ending)))
    }

    #[tokio::test]
    async fn a_good_backup_restores_and_stays_as_it_was() {
        let (config, keys, backup, dir) = backed_up().await;
        let before = files_of(&backup);
        for _ in 0..2 {
            let report = verify_backup(&backup, &config, keys.clone()).await.unwrap();
            assert!(report.ok, "{:?}", report);
            assert_eq!(report.content.tessellations.get("orders"), Some(&55), "{:?}", report);
            assert_eq!(Some(report.content.sequence), report.expected_sequence);
            assert!(report.files_listed.unwrap() > 0);
        }
        assert_eq!(files_of(&backup), before, "the check works on a copy");
        assert!(std::fs::read_dir(backup.parent().unwrap()).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".verifying-")), "the copy is removed");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_changed_byte_in_an_sstable_is_caught() {
        let (config, keys, backup, dir) = backed_up().await;
        let sst = first_with(&backup, ".hxs");
        let mut bytes = std::fs::read(&sst).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x40;
        std::fs::remove_file(&sst).unwrap();
        std::fs::write(&sst, &bytes).unwrap();
        let report = verify_backup(&backup, &config, keys).await.unwrap();
        assert!(!report.ok && report.content.failures > 0, "{:?}", report);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_missing_wal_segment_and_a_stray_file_are_caught() {
        let (config, keys, backup, dir) = backed_up().await;
        std::fs::remove_file(first_with(&backup, ".wal")).unwrap();
        std::fs::write(backup.join("stray.bin"), b"x").unwrap();
        let report = verify_backup(&backup, &config, keys).await.unwrap();
        assert!(!report.ok, "{:?}", report);
        let errors = report.content.errors.join("\n");
        assert!(errors.contains("is missing") && errors.contains("stray.bin wasn't written by the backup"), "{}", errors);
        std::fs::remove_dir_all(dir).ok();
    }
}