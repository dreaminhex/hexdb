// HexDB Core Engine: unique indexes on a split lattice
//
// Each partition checks its unique indexes against its own documents only, so on a split
// lattice a value also needs a reservation: a document of `_unique`, one per
// (tessellation, index, value), naming the document that holds the value. Its ID is a
// hash of those, and it's placed by its ID's slice like a user document, so every writer
// of a value meets the same reservation in the same partition
// (design/partitioning-stage-3.md, step 6).
//
// A write that sets a value it didn't hold reserves it, in the same commit when the
// reservation is in the document's partition, otherwise as a two-phase write. Releasing
// is lazy: deletes and changes leave their reservations, and the next writer of a value
// takes a reservation over once the document it names no longer holds the value (read
// and held until the decision, so it can't take the value back meanwhile).

use super::coordinator::{Part, Participants};
use super::{writes::BatchItem, EngineError, HexDBEngine};
use crate::document::{infer_fields_from_json, Document};
use crate::hex::DocKey;
use crate::wal::WalOp;
use anyhow::Result;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use ulid::Ulid;

/// The reservations of unique values on a split lattice.
pub const UNIQUE_TESSELLATION: &str = "_unique";

/// The reservation of `key` (an index's encoded values) of index `index` on `tess`.
pub(crate) fn reservation_id(tess: &str, index: &str, key: &[String]) -> Ulid {
    super::writes::doc_id_of(&json!([tess, index, key]).to_string())
}

/// A partition's reservations to write and documents to hold as reads.
type PartAdditions = (Vec<BatchItem>, Vec<(DocKey, u64)>);

/// What a write adds to keep its unique values unique across partitions: per partition,
/// reservations to write and documents to hold as reads.
#[derive(Default)]
pub(crate) struct Reservations {
    parts: BTreeMap<u32, PartAdditions>,
}

impl Reservations {
    fn part(&mut self, partition: u32) -> &mut PartAdditions {
        self.parts.entry(partition).or_default()
    }

    /// True when everything is in `partition` (or there's nothing).
    pub(crate) fn only_in(&self, partition: u32) -> bool {
        self.parts.keys().all(|p| *p == partition)
    }

    /// The writes and reads in `partition`, taken out.
    pub(crate) fn take(&mut self, partition: u32) -> PartAdditions {
        self.parts.remove(&partition).unwrap_or_default()
    }

    /// Add everything to the parts of a two-phase write.
    pub(crate) fn add_to(self, parts: &mut BTreeMap<u32, Part>) {
        for (partition, (writes, reads)) in self.parts {
            let part = parts.entry(partition).or_insert_with(|| Part { items: Vec::new(), reads: Vec::new(), cascade: None });
            part.items.extend(writes);
            part.reads.extend(reads);
        }
    }
}

impl HexDBEngine {
    /// The unique indexes of `tess` that need reservations on a split lattice, as (name,
    /// fields). A files tessellation's path index stays unique per partition.
    fn reserved_indexes(&self, tess: &str) -> Vec<(String, String)> {
        let files = self.tessellation_info(tess).is_some_and(|i| i.is_files());
        let indexes = self.indexes.read().unwrap();
        indexes
            .by_tessellation
            .get(tess)
            .map(|list| list.iter().filter(|i| i.def.unique && !(files && i.def.name == crate::files::PATH_INDEX)).map(|i| (i.def.name.clone(), i.def.fields.join(" + "))).collect())
            .unwrap_or_default()
    }

    /// The values `doc` has for unique index `index`, encoded as the index keeps them.
    fn unique_keys_of(&self, index: &str, doc: &Document) -> Vec<Vec<String>> {
        let indexes = self.indexes.read().unwrap();
        indexes.by_tessellation.get(&doc.tessellation).and_then(|list| list.iter().find(|i| i.def.name == index)).map(|i| i.unique_keys(doc)).unwrap_or_default()
    }

    /// On a split lattice: the reservations the documents `items` put need for the unique
    /// values they didn't hold before. Refused (409) if another document holds one.
    pub(crate) async fn unique_reservations(&self, items: &[BatchItem], net: &dyn Participants) -> Result<Reservations> {
        let map = self.partition_map();
        let mut out = Reservations::default();
        if map.is_single() {
            return Ok(out);
        }
        let mut claimed: HashSet<Ulid> = HashSet::new();
        for item in items {
            let WalOp::Put(doc) = &item.op else { continue };
            let indexes = self.reserved_indexes(&doc.tessellation);
            if indexes.is_empty() {
                continue;
            }
            let tess = doc.tessellation.as_str();
            let home = map.partition_of(&item.key.tessellation, item.key.id);
            let previous = net.read(home, vec![item.key.clone()]).await?.pop().and_then(|(d, _)| d);
            for (name, fields) in indexes {
                let before: HashSet<Vec<String>> = previous.as_ref().map(|p| self.unique_keys_of(&name, p)).unwrap_or_default().into_iter().collect();
                for key in self.unique_keys_of(&name, doc) {
                    if before.contains(&key) {
                        continue;
                    }
                    let id = reservation_id(tess, &name, &key);
                    if !claimed.insert(id) {
                        return Err(EngineError::Conflict(format!("Unique index '{}' on '{}': two documents in this request share a {}.", name, tess, fields)).into());
                    }
                    let reservation = DocKey::new(UNIQUE_TESSELLATION, id);
                    let at = map.partition_of(UNIQUE_TESSELLATION, id);
                    let (current, seq) = net.read(at, vec![reservation.clone()]).await?.pop().unwrap_or((None, 0));
                    let holder = current.and_then(|r| r.data_json()["doc"].as_str().and_then(|s| Ulid::from_string(s).ok()));
                    if let Some(holder) = holder {
                        if holder == item.key.id {
                            // Already this document's: held, so no one takes it over meanwhile.
                            out.part(at).1.push((reservation, seq));
                            continue;
                        }
                        let other = DocKey::new(tess, holder);
                        let holds = match items.iter().find(|i| i.key == other) {
                            // Changed in this same write: its new state decides.
                            Some(i) => matches!(&i.op, WalOp::Put(o) if self.unique_keys_of(&name, o).contains(&key)),
                            None => {
                                let other_at = map.partition_of(tess, holder);
                                let (found, other_seq) = net.read(other_at, vec![other.clone()]).await?.pop().unwrap_or((None, 0));
                                out.part(other_at).1.push((other, other_seq));
                                found.is_some_and(|o| self.unique_keys_of(&name, &o).contains(&key))
                            }
                        };
                        if holds {
                            return Err(EngineError::Conflict(format!("Unique index '{}' on '{}': document {} already has this {}.", name, tess, holder, fields)).into());
                        }
                    }
                    let data = json!({ "tessellation": tess, "index": name, "doc": item.key.id.to_string(), "key": key });
                    let put = Document { id, tessellation: UNIQUE_TESSELLATION.into(), data: infer_fields_from_json(&data), ttl: None };
                    out.part(at).0.push(BatchItem { key: reservation, op: WalOp::Put(put), expected_seq: Some(seq) });
                }
            }
        }
        Ok(out)
    }
}
