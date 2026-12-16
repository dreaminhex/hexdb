// HexDB Core Engine: durable change history
//
// The change feed keeps the most recent changes in memory. Older changes are
// read back from the WAL archive (see `wal`), so a consumer that was away
// (a replica, a plugin, a `/changes` client) can resume from its cursor
// instead of starting over, as long as the archive still reaches back that far
// (`storage.change_history_hours` and `change_history_mb`).

use super::HexDBEngine;
use crate::{
    changes::{Change, ChangeKind, HistoryExpired},
    wal::{self, WalOp},
};
use crate::clock::UtcTime;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tracing::warn;

impl HexDBEngine {
    /// True if retired WAL segments are archived as change history.
    pub(crate) fn keeps_change_history(&self) -> bool {
        self.live().change_history_hours > 0
    }

    /// Up to `limit` changes after `after`, oldest first: from memory when the
    /// feed still holds them, otherwise from the archive. Callers page by
    /// passing the last change's `seq`; an empty result means caught up.
    /// Never ends inside a commit (see `changes::whole_commits`), so a replica
    /// applying what it reads exposes each transaction whole or not at all; a
    /// single commit bigger than `limit` comes whole.
    pub async fn changes_after(&self, after: u64, limit: usize) -> Result<Vec<Arc<Change>>, HistoryExpired> {
        let read = match self.changes.since(after, limit) {
            Ok(changes) => changes,
            Err(expired) => self.changes_from_disk(after, expired.available_after, limit).await?,
        };
        match crate::changes::whole_commits(read.clone(), limit) {
            Some(changes) => Ok(changes),
            None => {
                // The first commit is longer than the limit: read up to its end.
                let end = read.first().map(|c| c.commit_end()).unwrap_or(after);
                let wanted = (end.saturating_sub(after)).max(1) as usize;
                let read = match self.changes.since(after, wanted) {
                    Ok(changes) => changes,
                    Err(expired) => self.changes_from_disk(after, expired.available_after, wanted).await?,
                };
                Ok(read.into_iter().take_while(|c| c.seq <= end).collect())
            }
        }
    }

    /// Changes in `(after, up_to]` from the WAL archive and live segments.
    async fn changes_from_disk(&self, after: u64, up_to: u64, limit: usize) -> Result<Vec<Arc<Change>>, HistoryExpired> {
        let dir = self.wal_dir.clone();
        let keys = self.keys.clone();
        let read = tokio::task::spawn_blocking(move || {
            let floor = wal::history_floor(&dir).ok().flatten();
            (wal::read_history(&dir, &keys, after, up_to, limit), floor)
        })
        .await;
        let (result, floor) = match read {
            Ok(r) => r,
            Err(e) => {
                warn!("⚠️ Reading the change history failed: {}", e);
                return Err(HistoryExpired { available_after: up_to });
            }
        };
        let ops = match result {
            Ok(Some(ops)) => ops,
            Ok(None) => return Err(HistoryExpired { available_after: floor.unwrap_or(up_to).max(after).min(up_to) }),
            Err(e) => {
                warn!("⚠️ Reading the change history failed: {:#}", e);
                return Err(HistoryExpired { available_after: up_to });
            }
        };
        let mut changes: Vec<Change> = ops
            .into_iter()
            .filter_map(|h| {
                let timestamp = UtcTime::from_millis(h.time).unwrap_or_else(UtcTime::now);
                let (kind, tessellation, id, document) = match h.op {
                    WalOp::Put(doc) => {
                        let doc = self.sealer.seal_document(&doc, &self.doc_sealed_paths(&doc));
                        (ChangeKind::Put, doc.tessellation.clone(), Some(doc.id), Some(doc))
                    }
                    WalOp::Delete { tessellation, id } => (ChangeKind::Delete, tessellation, Some(id), None),
                    WalOp::Batch(_) => return None,
                };
                Some(Change { seq: h.seq, timestamp, kind, tessellation, id, document, created: h.created, origin: h.origin, commit_last: h.commit_last })
            })
            .collect();
        // Tessellation drops aren't WAL records; the catalog remembers when they happened.
        let last = changes.last().map(|c| c.seq).unwrap_or(up_to);
        let drops: Vec<(String, u64)> = {
            let catalog = self.catalog.lock().unwrap();
            catalog.dropped.iter().filter(|(_, seq)| **seq > after && **seq <= last).map(|(n, s)| (n.clone(), *s)).collect()
        };
        for (tessellation, seq) in drops {
            changes.push(Change { seq, timestamp: UtcTime::now(), kind: ChangeKind::DropTessellation, tessellation, id: None, document: None, created: false, origin: None, commit_last: 0 });
        }

        changes.sort_by_key(|c| c.seq);
        // Whole WAL records (commits) were read; `changes_after` trims to the limit between commits.
        Ok(changes.into_iter().map(Arc::new).collect())
    }

    /// Delete archived history beyond the configured limits.
    pub(crate) async fn prune_change_history(&self) {
        let keep_from = self.keep_unshipped();
        if !self.keeps_change_history() && keep_from.is_none() {
            return;
        }
        let dir = self.wal_dir.clone();
        let keys = self.keys.clone();
        let live = self.live();
        // Without a change history the archive only holds segments waiting to be shipped.
        let max_age = std::time::Duration::from_secs(live.change_history_hours * 3600);
        let max_bytes = if self.keeps_change_history() { live.change_history_mb.saturating_mul(1024 * 1024) } else { 0 };
        let keep_from = keep_from.unwrap_or(u64::MAX);
        match tokio::task::spawn_blocking(move || wal::prune_archive(&dir, &keys, max_age, max_bytes, keep_from)).await {
            Ok(Ok(0)) => {}
            Ok(Ok(n)) => tracing::debug!("🗂️ Pruned {} archived WAL segment(s) from the change history.", n),
            Ok(Err(e)) => warn!("⚠️ Pruning the change history failed: {:#}", e),
            Err(e) => warn!("⚠️ Pruning the change history failed: {}", e),
        }
    }

    /// The oldest sequence number the change history can resume after.
    pub fn history_available_after(&self) -> u64 {
        let memory = self.changes.available_after();
        match wal::history_floor(&self.wal_dir) {
            Ok(Some(floor)) => floor.min(memory),
            _ => memory,
        }
    }
}

/// The change feed from a position: the history on disk first, then live.
/// Falling behind the live feed re-reads from the history instead of losing changes.
pub struct ChangeReader {
    /// The last change returned (or the starting position).
    pub cursor: u64,
    backlog: VecDeque<Arc<Change>>,
    receiver: Option<tokio::sync::broadcast::Receiver<Arc<Change>>>,
    /// Change positions that couldn't be delivered because the history no longer had them.
    pub skipped: u64,
}

impl ChangeReader {
    /// Read changes after `cursor`.
    pub fn new(cursor: u64) -> Self {
        ChangeReader { cursor, backlog: VecDeque::new(), receiver: None, skipped: 0 }
    }

    /// The next change, or None if the feed closed.
    pub async fn next(&mut self, engine: &HexDBEngine) -> Option<Arc<Change>> {
        loop {
            if let Some(change) = self.backlog.pop_front() {
                if change.seq <= self.cursor {
                    continue;
                }
                self.cursor = change.seq;
                return Some(change);
            }
            if self.receiver.is_none() {
                if self.cursor < engine.changes.available_after() {
                    match engine.changes_after(self.cursor, 1000).await {
                        Ok(page) if !page.is_empty() => {
                            self.backlog.extend(page);
                            continue;
                        }
                        Ok(_) => {}
                        Err(expired) => {
                            self.skipped += expired.available_after.saturating_sub(self.cursor);
                            self.cursor = expired.available_after;
                            continue;
                        }
                    }
                }
                match engine.changes.follow(self.cursor) {
                    Ok((backlog, receiver)) => {
                        self.backlog.extend(backlog);
                        self.receiver = Some(receiver);
                    }
                    Err(expired) => {
                        // Rolled past memory meanwhile; read from disk again.
                        if engine.changes_after(self.cursor, 1).await.is_err() {
                            self.skipped += expired.available_after.saturating_sub(self.cursor);
                            self.cursor = expired.available_after;
                        }
                    }
                }
                continue;
            }
            match self.receiver.as_mut().unwrap().recv().await {
                Ok(change) => {
                    if change.seq > self.cursor {
                        self.cursor = change.seq;
                        return Some(change);
                    }
                }
                // Fell behind the live feed: catch up from the history.
                Err(RecvError::Lagged(_)) => self.receiver = None,
                Err(RecvError::Closed) => return None,
            }
        }
    }

    /// A change that is already waiting, without blocking.
    pub fn ready(&mut self) -> Option<Arc<Change>> {
        loop {
            let change = match self.backlog.pop_front() {
                Some(change) => change,
                None => self.receiver.as_mut()?.try_recv().ok()?,
            };
            if change.seq > self.cursor {
                self.cursor = change.seq;
                return Some(change);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[tokio::test]
    async fn archived_outbox_snapshots_stay_sealed_in_changes() {
        let (engine, dir) = crate::engine::test_engine().await;
        engine.insert_json("orders", json!({"secret": "outbox-history-secret"}), None).await.unwrap();
        let changes = engine.changes_from_disk(0, engine.changes.published_seq(), 100).await.unwrap();
        let change = changes.iter().find(|change| change.tessellation == crate::integrations::OUTBOX_TESSELLATION).unwrap();
        assert!(!serde_json::to_string(change.as_ref()).unwrap().contains("outbox-history-secret"));
        assert_eq!(change.document_open().unwrap().data_json()["committed_document"]["secret"], "outbox-history-secret");
        engine.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
