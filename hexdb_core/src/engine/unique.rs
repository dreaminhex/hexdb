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

use super::coordinator::{LatticeParticipants, Part, Participants};
use super::{writes::BatchItem, EngineError, HexDBEngine};
use crate::document::{infer_fields_from_json, Document};
use crate::hex::DocKey;
use crate::index::{IndexDef, IndexInfo};
use crate::wal::WalOp;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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
        self.reservations_for(items, net, None).await
    }

    /// `unique_reservations`, or with `backfill` (an index being built) every value the
    /// documents have for that index, held before or not.
    async fn reservations_for(&self, items: &[BatchItem], net: &dyn Participants, backfill: Option<&str>) -> Result<Reservations> {
        let map = self.partition_map();
        let mut out = Reservations::default();
        if map.is_single() {
            return Ok(out);
        }
        let mut claimed: HashSet<Ulid> = HashSet::new();
        for item in items {
            let WalOp::Put(doc) = &item.op else { continue };
            let mut indexes = self.reserved_indexes(&doc.tessellation);
            if let Some(only) = backfill {
                indexes.retain(|(name, _)| name == only);
            }
            if indexes.is_empty() {
                continue;
            }
            let tess = doc.tessellation.as_str();
            let home = map.partition_of(&item.key.tessellation, item.key.id);
            let previous = match backfill {
                Some(_) => None,
                None => net.read(home, vec![item.key.clone()]).await?.pop().and_then(|(d, _)| d),
            };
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

/// A step of building a unique index on a split lattice, sent by partition 0 to every
/// partition's Overseer (see `HexDBEngine::create_unique_index_across`).
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum IndexCall {
    /// Add the index here, built from this partition's documents (refused on a duplicate
    /// among them). From then on, writes here reserve its values.
    Add { tessellation: String, def: IndexDef },
    /// Reserve the index's values of this partition's documents.
    Reserve { tessellation: String, index: String },
    /// Drop the index here: the build failed.
    Drop { tessellation: String, index: String },
}

/// Documents per two-phase write when reserving existing values.
const RESERVE_BATCH: usize = 200;

impl HexDBEngine {
    /// Create a unique index on a split lattice, online: here, then in every other
    /// partition (whose writes then reserve its values), then each partition reserves its
    /// documents' values. A duplicate anywhere drops it everywhere (409). Runs on
    /// partition 0's Overseer, under the layout lock, so the map doesn't change meanwhile.
    pub(crate) async fn create_unique_index_across(&self, tess: &str, def: IndexDef) -> Result<IndexInfo> {
        let def = def.validated()?;
        let net = LatticeParticipants(self);
        let me = self.my_partition().unwrap_or(0);
        let partitions: Vec<u32> = self.partition_map().partitions.iter().map(|p| p.id).collect();
        let info = self.create_index_unchecked(tess, def.clone()).await?;
        let built = async {
            for partition in partitions.iter().copied().filter(|p| *p != me) {
                net.index(partition, IndexCall::Add { tessellation: tess.to_string(), def: def.clone() }).await?;
            }
            for partition in partitions.iter().copied() {
                net.index(partition, IndexCall::Reserve { tessellation: tess.to_string(), index: def.name.clone() }).await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(e) = built {
            for partition in partitions.iter().copied().filter(|p| *p != me) {
                if let Err(dropped) = net.index(partition, IndexCall::Drop { tessellation: tess.to_string(), index: def.name.clone() }).await {
                    tracing::warn!("⚠️ Couldn't drop the failed unique index '{}' on '{}' in partition {}: {:#}", def.name, tess, partition, dropped);
                }
            }
            self.drop_index_unchecked(tess, &def.name)?;
            return Err(e);
        }
        Ok(info)
    }

    /// Answer a step of building a unique index (see `IndexCall`).
    pub(crate) async fn answer_index(&self, call: IndexCall) -> Result<Value> {
        match call {
            IndexCall::Add { tessellation, def } => {
                // The definition normally arrives with partition 0's catalog: waiting for it
                // keeps an older catalog, still on its way, from dropping an index added here
                // first. Added here only if it doesn't come (or failed to build here, which
                // gives the reason).
                let has = || self.list_indexes(&tessellation).iter().any(|i| i.def.name == def.name);
                for _ in 0..120 {
                    if has() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                if !has() {
                    self.create_index_unchecked(&tessellation, def).await?;
                }
            }
            IndexCall::Reserve { tessellation, index } => self.reserve_existing(&tessellation, &index).await?,
            IndexCall::Drop { tessellation, index } => {
                self.drop_index_unchecked(&tessellation, &index)?;
            }
        }
        Ok(Value::Null)
    }

    /// Reserve the values of index `index` that this partition's documents of `tess`
    /// have, in batches: each a two-phase write of the reservations that holds the
    /// documents as reads, so none changes in between (a batch that loses is read again).
    async fn reserve_existing(&self, tess: &str, index: &str) -> Result<()> {
        let net = LatticeParticipants(self);
        let me = self.my_partition().unwrap_or(0);
        let mut after = None;
        loop {
            let page = self.list_documents(tess, after, RESERVE_BATCH).await?;
            let mut done = false;
            for _ in 0..super::MAX_WRITE_RETRIES {
                let mut items = Vec::new();
                let mut reads = Vec::new();
                for doc in &page.documents {
                    let key = DocKey::new(tess, doc.id);
                    let (Some(current), seq) = self.read_latest(&key).await? else { continue };
                    reads.push((key.clone(), seq));
                    items.push(BatchItem { key, op: WalOp::Put(current), expected_seq: Some(seq) });
                }
                let reserved = self.reservations_for(&items, &net, Some(index)).await?;
                if reserved.parts.values().all(|(writes, _)| writes.is_empty()) {
                    done = true;
                    break;
                }
                let mut parts = BTreeMap::new();
                parts.insert(me, Part { items: Vec::new(), reads, cascade: None });
                reserved.add_to(&mut parts);
                if self.coordinate(me, parts, &net, None).await?.is_some() {
                    done = true;
                    break;
                }
            }
            if !done {
                return Err(EngineError::Conflict(format!("The documents of '{}' are changing too fast to reserve the values of '{}'; try again.", tess, index)).into());
            }
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(()),
            }
        }
    }
}

impl HexDBEngine {
    /// An upsert by `key` on a split lattice: the key fields must be a unique index's, so
    /// each document's key leads to its reservation and the document holding it, in any
    /// partition. Those are replaced (at the version read), the rest inserted here, all in
    /// one transaction; a lost race (409) is planned again a few times.
    pub(crate) async fn upsert_across(
        &self,
        tess: &str,
        key: &[String],
        docs: &[Value],
        ttl: Option<i64>,
        idem: Option<super::writes::IdempotencyKey>,
    ) -> Result<super::writes::Outcome<super::writes::UpsertSummary>> {
        use super::transactions::{TxOpKind, TxOperation, MAX_TRANSACTION_OPS};
        if docs.len() > MAX_TRANSACTION_OPS {
            return Err(EngineError::Invalid(format!("On a split lattice an upsert writes at most {} documents (it runs as one transaction).", MAX_TRANSACTION_OPS)).into());
        }
        let wanted: HashSet<&str> = key.iter().map(String::as_str).collect();
        let index = {
            let indexes = self.indexes.read().unwrap();
            indexes
                .by_tessellation
                .get(tess)
                .and_then(|list| list.iter().find(|i| i.def.unique && i.def.fields.len() == wanted.len() && i.def.fields.iter().all(|f| wanted.contains(f.as_str()))))
                .map(|i| i.def.name.clone())
        };
        let index = index.ok_or_else(|| {
            EngineError::Conflict(format!(
                "cross_partition: on a split lattice, an upsert's key fields need a unique index ({}); create one, then upsert. Nothing was written.",
                key.join(" + ")
            ))
        })?;
        let net = LatticeParticipants(self);
        let map = self.partition_map();
        let mut last = None;
        for _ in 0..super::MAX_WRITE_RETRIES {
            let mut ops = Vec::with_capacity(docs.len());
            for json in docs {
                let probe = Document { id: Ulid::nil(), tessellation: tess.to_string(), data: infer_fields_from_json(json), ttl: None };
                let mut existing = None;
                if let Some(value) = self.unique_keys_of(&index, &probe).into_iter().next() {
                    let id = reservation_id(tess, &index, &value);
                    let (reservation, _) = net.read(map.partition_of(UNIQUE_TESSELLATION, id), vec![DocKey::new(UNIQUE_TESSELLATION, id)]).await?.pop().unwrap_or((None, 0));
                    if let Some(holder) = reservation.and_then(|r| r.data_json()["doc"].as_str().and_then(|s| Ulid::from_string(s).ok())) {
                        let (doc, seq) = net.read(map.partition_of(tess, holder), vec![DocKey::new(tess, holder)]).await?.pop().unwrap_or((None, 0));
                        if doc.is_some_and(|d| self.unique_keys_of(&index, &d).contains(&value)) {
                            existing = Some((holder, seq));
                        }
                    }
                }
                let (kind, id, if_version) = match existing {
                    Some((id, seq)) => (TxOpKind::Replace, Some(id), Some(self.doc_version(tess, id, seq))),
                    None => (TxOpKind::Insert, None, None),
                };
                ops.push(TxOperation { kind, tessellation: tess.to_string(), id, data: Some(json.clone()), ttl, if_version, if_match: None, filter: None, filter_source: None });
            }
            match self.run_transaction(&ops, idem.clone(), &net).await {
                Ok(outcome) => {
                    return Ok(outcome.map(|result| {
                        let mut summary = super::writes::UpsertSummary::default();
                        for r in &result.results {
                            if r.op == TxOpKind::Insert {
                                summary.inserted += 1;
                            } else {
                                summary.replaced += 1;
                            }
                            summary.ids.push(r.id.clone());
                        }
                        summary
                    }))
                }
                Err(e) if matches!(e.downcast_ref::<EngineError>(), Some(EngineError::Conflict(_))) => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| EngineError::Conflict("The documents are being modified concurrently; try again.".into()).into()))
    }
}
