// HexDB Core Engine: reading a restored copy back (design/verified-recovery.md)
//
// Run on an engine opened offline on a scratch copy of a backup or a restored
// history: every document of every tessellation is read through the normal read
// path (decrypted, its fragments checked, parsed) and every chunk of file content
// is read from this hex's own store. Nothing is fetched from other hexes.

use super::HexDBEngine;
use crate::hex::DocKey;
use std::collections::BTreeMap;

/// What reading a restored copy found.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ContentCheck {
    /// The newest sequence number recovery reached.
    pub sequence: u64,
    /// Documents read per tessellation.
    pub tessellations: BTreeMap<String, usize>,
    pub documents: usize,
    /// File chunks (and chunk lists) read.
    pub chunks: usize,
    /// How many things couldn't be read.
    pub failures: usize,
    /// The first of them: tessellation and document ID, or chunk ID, and why. Never contents.
    pub errors: Vec<String>,
}

/// At most this many problems are described (`failures` counts them all).
pub const MAX_ERRORS: usize = 20;

impl ContentCheck {
    pub fn fail(&mut self, message: String) {
        self.failures += 1;
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(message);
        }
    }
}

impl HexDBEngine {
    /// Read everything this hex holds. Meant for a copy opened offline, not a serving hex.
    pub async fn check_contents(&self) -> ContentCheck {
        let mut check = ContentCheck { sequence: self.state.lock().await.next_seq.saturating_sub(1), ..Default::default() };
        let mut names: Vec<String> = self.tessellations().into_iter().map(|(name, _)| name).collect();
        names.sort();
        for tess in names {
            let mut read = 0;
            let mut after = None;
            loop {
                let ids = self.visible_ids_after(&tess, after, 1000).await;
                let Some(last) = ids.last().copied() else { break };
                for id in ids {
                    match self.read_latest(&DocKey::new(&tess, id)).await {
                        Ok((Some(_), _)) => read += 1,
                        // Expired between the listing and the read.
                        Ok((None, _)) => {}
                        Err(e) => check.fail(format!("{} document {}: {:#}", tess, id, e)),
                    }
                }
                after = Some(last);
            }
            check.documents += read;
            check.tessellations.insert(tess, read);
        }
        let (chunks, errors) = self.check_file_chunks().await;
        check.chunks = chunks;
        for error in errors {
            check.fail(error);
        }
        check
    }
}
