// HexDB Core Audit chain: every stored audit event is linked to the one before it
//
// Each event the hex stores gets `chain` (an ID, new each time this hex starts storing
// events: at start, and after every role change), `seq` (1, 2, 3... in the chain), `prev`
// (the previous event's hash) and `hash` (SHA-256 of the event's canonical JSON without
// `hash`). A new chain begins with `audit.chain_started`, naming the head of the chain
// before it (`previous`: chain, seq, hash), so chains link up across restarts, failovers
// and restores.
//
// Deleting, changing or reordering an event breaks the chain: `verify` recomputes every
// hash and link and reports where. It runs every hour on the hex that stores events, and
// on request (`GET /audit/verify`, `hexdb audit verify`); a new problem is audited as
// `audit.tampered` and sent to administrators by email and every alert channel at once.
//
// What this can't show on its own: events removed from the start of a chain look like
// events that expired. The write-once archive (design/audit-integrity.md, section 2)
// closes that.

use crate::audit::{AuditEvent, AUDIT_TESSELLATION};
use crate::engine::{DocumentQuery, HexDBEngine};
use crate::filter::{Filter, SortKey};
use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use ulid::Ulid;

/// How often the hex that stores events verifies the whole trail.
pub const VERIFY_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// The action that starts a chain.
pub const CHAIN_STARTED: &str = "audit.chain_started";

#[derive(Default)]
pub struct Runtime {
    head: tokio::sync::Mutex<Option<Head>>,
    /// Bumped on every role change: the next event stored starts a new chain.
    generation: AtomicU64,
    /// Problems already alerted, so each is sent once.
    alerted: Mutex<HashSet<String>>,
    last: Mutex<Option<Report>>,
}

impl Runtime {
    /// A role change: another hex may have stored events meanwhile, so a new chain starts.
    pub fn new_generation(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

struct Head {
    generation: u64,
    chain: String,
    seq: u64,
    hash: String,
}

/// JSON with every object's keys sorted and no whitespace: the bytes a hash covers.
pub fn canonical(value: &Value) -> Vec<u8> {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> = map.iter().map(|(k, v)| (k, sorted(v))).collect();
                let mut out = Map::new();
                for (k, v) in ordered {
                    out.insert(k.clone(), v);
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    // serde_json writes a map in its iteration order; build the string by hand so the
    // order holds whether or not serde_json keeps insertion order.
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String((*k).clone()).to_string());
                    out.push(':');
                    write(&map[*k], out);
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(v, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    write(&sorted(value), &mut out);
    out.into_bytes()
}

/// An event's hash: SHA-256 (hex) of its canonical JSON without `hash` (and the
/// document's `id`, which isn't part of the event).
pub fn event_hash(event: &Value) -> String {
    let mut body = event.clone();
    if let Some(map) = body.as_object_mut() {
        map.remove("hash");
        map.remove("id");
    }
    hex::encode(Sha256::digest(canonical(&body)))
}

/// What a verification found.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Report {
    /// When it ran (epoch milliseconds).
    pub checked_at: i64,
    /// Chained events checked.
    pub events: usize,
    /// Events from before 2.7.2, which aren't chained.
    pub unchained: usize,
    pub chains: Vec<ChainSummary>,
    /// Empty when the trail is whole.
    pub problems: Vec<Problem>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ChainSummary {
    pub chain: String,
    pub hex: String,
    pub first_seq: u64,
    pub last_seq: u64,
    pub events: usize,
    pub first_time: i64,
    pub last_time: i64,
    /// The first events are gone: expired by retention, or removed (the archive tells which).
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Hash)]
pub struct Problem {
    /// `changed` (an event's content doesn't match its hash, or its link to the one before),
    /// `missing` (a sequence number is absent), `link` (a chain doesn't continue from where
    /// the next one says), or `fork` (a chain went on after the next one started).
    pub kind: String,
    pub chain: String,
    pub seq: u64,
    pub detail: String,
}

impl Problem {
    fn key(&self) -> String {
        format!("{}:{}:{}", self.kind, self.chain, self.seq)
    }
}

struct Stored {
    seq: u64,
    prev: String,
    hash: String,
    time: i64,
    hex: String,
    computed: String,
    action: String,
    details: Value,
}

/// Check every chain in `docs` (the trail's documents). `head` is this hex's current
/// chain head, if it's storing events: a chain that stops short of it lost its newest
/// events. `forever` is true when events never expire, so nothing may be missing at a
/// chain's start either.
pub fn verify_documents(docs: &[Value], head: Option<(&str, u64)>, forever: bool, now: i64) -> Report {
    let mut report = Report { checked_at: now, ..Default::default() };
    let mut chains: BTreeMap<String, Vec<Stored>> = BTreeMap::new();
    for doc in docs {
        let (Some(chain), Some(seq)) = (doc.get("chain").and_then(Value::as_str), doc.get("seq").and_then(Value::as_u64)) else {
            report.unchained += 1;
            continue;
        };
        report.events += 1;
        let s = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        chains.entry(chain.to_string()).or_default().push(Stored {
            seq,
            prev: s("prev"),
            hash: s("hash"),
            time: doc.get("time").and_then(Value::as_i64).unwrap_or_default(),
            hex: s("hex"),
            computed: event_hash(doc),
            action: s("action"),
            details: doc.get("details").cloned().unwrap_or(Value::Null),
        });
    }
    let problem = |kind: &str, chain: &str, seq: u64, detail: String| Problem { kind: kind.into(), chain: chain.into(), seq, detail };
    let mut problems = Vec::new();
    for (chain, events) in chains.iter_mut() {
        events.sort_by_key(|e| e.seq);
        let first = &events[0];
        // A chain starts with audit.chain_started at seq 1; a later first event means the
        // start is gone.
        let truncated = first.seq > 1;
        if truncated && forever {
            problems.push(problem("missing", chain, 1, format!("events 1 to {} of this chain are gone, and events never expire here", first.seq - 1)));
        }
        if first.seq == 1 && !first.prev.is_empty() {
            problems.push(problem("changed", chain, 1, "the first event of the chain names a previous event".into()));
        }
        for (i, e) in events.iter().enumerate() {
            if e.computed != e.hash {
                problems.push(problem("changed", chain, e.seq, "the event doesn't match its hash: it was changed after it was stored".into()));
            }
            if i > 0 {
                let before = &events[i - 1];
                if e.seq == before.seq {
                    problems.push(problem("changed", chain, e.seq, "two events have this sequence number".into()));
                } else if e.seq != before.seq + 1 {
                    problems.push(problem("missing", chain, before.seq + 1, format!("events {} to {} are gone", before.seq + 1, e.seq - 1)));
                } else if e.prev != before.hash {
                    problems.push(problem("changed", chain, e.seq, "the event doesn't link to the one before it".into()));
                }
            }
        }
        if let Some((head_chain, head_seq)) = head {
            let last = events.last().map(|e| e.seq).unwrap_or_default();
            if head_chain == chain && last < head_seq {
                problems.push(problem("missing", chain, last + 1, format!("the newest events, {} to {}, are gone", last + 1, head_seq)));
            }
        }
        report.chains.push(ChainSummary {
            chain: chain.clone(),
            hex: first.hex.clone(),
            first_seq: first.seq,
            last_seq: events.last().map(|e| e.seq).unwrap_or_default(),
            events: events.len(),
            first_time: events.iter().map(|e| e.time).min().unwrap_or_default(),
            last_time: events.iter().map(|e| e.time).max().unwrap_or_default(),
            truncated,
        });
    }
    // Each chain_started names the head of the chain before it.
    for (chain, events) in &chains {
        let Some(start) = events.iter().find(|e| e.seq == 1 && e.action == CHAIN_STARTED) else { continue };
        let previous = &start.details["previous"];
        let (Some(prev_chain), Some(prev_seq), Some(prev_hash)) = (previous["chain"].as_str(), previous["seq"].as_u64(), previous["hash"].as_str()) else { continue };
        let Some(before) = chains.get(prev_chain) else { continue }; // expired, or another hex's trail
        match before.iter().find(|e| e.seq == prev_seq) {
            Some(e) if e.hash != prev_hash => problems.push(problem("link", chain, 1, format!("it continues from event {} of chain {}, which is different now", prev_seq, prev_chain))),
            Some(_) => {}
            None => {
                let last = before.last().map(|e| e.seq).unwrap_or_default();
                if last < prev_seq {
                    problems.push(problem("missing", prev_chain, last + 1, format!("the chain ended at event {}, but chain {} continued from event {}: the last events are gone", prev_seq, chain, prev_seq)));
                }
            }
        }
        if let Some(after) = before.iter().find(|e| e.seq > prev_seq) {
            problems.push(problem("fork", prev_chain, after.seq, format!("chain {} took over at event {}, but this chain went on: two hexes stored events at once", chain, prev_seq)));
        }
    }
    report.chains.sort_by_key(|c| c.first_time);
    report.problems = problems;
    report
}

impl HexDBEngine {
    /// Store an event as the next link of this hex's chain, starting a chain first if
    /// there's none yet (at start, or after a role change).
    pub(crate) async fn store_chained(&self, event: &AuditEvent, ttl: Option<i64>) -> Result<()> {
        let mut guard = self.audit_chain.head.lock().await;
        let generation = self.audit_chain.generation.load(Ordering::Acquire);
        if guard.as_ref().is_none_or(|h| h.generation != generation) {
            let previous = self.newest_chain_head().await?;
            let mut head = Head { generation, chain: Ulid::generate().to_string(), seq: 0, hash: String::new() };
            let start = AuditEvent { hex: self.name.clone(), ..AuditEvent::new("system", CHAIN_STARTED, &self.name) }.details(json!({ "previous": previous }));
            self.append(&mut head, &start, ttl).await?;
            *guard = Some(head);
        }
        let head = guard.as_mut().expect("a chain head");
        self.append(head, event, ttl).await
    }

    async fn append(&self, head: &mut Head, event: &AuditEvent, ttl: Option<i64>) -> Result<()> {
        let mut value = serde_json::to_value(event)?;
        let map = value.as_object_mut().ok_or_else(|| anyhow::anyhow!("an audit event isn't an object"))?;
        map.insert("chain".into(), json!(head.chain));
        map.insert("seq".into(), json!(head.seq + 1));
        map.insert("prev".into(), json!(head.hash));
        let hash = event_hash(&value);
        value["hash"] = json!(hash);
        self.put_system_document(AUDIT_TESSELLATION, Ulid::generate(), value, ttl).await?;
        head.seq += 1;
        head.hash = hash;
        Ok(())
    }

    /// The head of the chain stored most recently: its chain, newest seq and hash (null
    /// when the trail has no chained event).
    async fn newest_chain_head(&self) -> Result<Value> {
        if !self.tessellation_exists(AUDIT_TESSELLATION) {
            return Ok(Value::Null);
        }
        // Events carry the time of the hex they happened on, so the newest by time is only
        // a pointer to the chain; its head is that chain's highest seq among recent events.
        let page = self
            .query_documents(
                AUDIT_TESSELLATION,
                &DocumentQuery { filter: Filter::parse(&json!({}))?, sort: vec![SortKey { field: "time".into(), descending: true }], offset: 0, limit: 500, after: None, with_total: false },
            )
            .await?;
        let docs: Vec<Value> = page.documents.iter().map(|d| d.data_json()).collect();
        let Some(chain) = docs.iter().find_map(|d| d.get("chain").and_then(Value::as_str)) else { return Ok(Value::Null) };
        let head = docs.iter().filter(|d| d.get("chain").and_then(Value::as_str) == Some(chain)).max_by_key(|d| d.get("seq").and_then(Value::as_u64).unwrap_or_default());
        Ok(head.map(|d| json!({ "chain": chain, "seq": d["seq"], "hash": d["hash"] })).unwrap_or(Value::Null))
    }

    /// Every event of the trail on this hex, as stored.
    pub(crate) async fn audit_documents(&self) -> Result<Vec<Value>> {
        let mut docs = Vec::new();
        if !self.tessellation_exists(AUDIT_TESSELLATION) {
            return Ok(docs);
        }
        let mut after = None;
        loop {
            let page = self
                .query_documents(AUDIT_TESSELLATION, &DocumentQuery { filter: Filter::parse(&json!({}))?, sort: Vec::new(), offset: 0, limit: 1000, after, with_total: false })
                .await?;
            docs.extend(page.documents.iter().map(|d| d.data_json()));
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        Ok(docs)
    }

    /// Verify the whole trail on this hex.
    pub async fn verify_audit(&self) -> Result<Report> {
        let docs = self.audit_documents().await?;
        let head = {
            let guard = self.audit_chain.head.lock().await;
            guard.as_ref().map(|h| (h.chain.clone(), h.seq))
        };
        let forever = self.live().audit_retention_days == 0;
        let report = verify_documents(&docs, head.as_ref().map(|(c, s)| (c.as_str(), *s)), forever, crate::clock::now_ms());
        *self.audit_chain.last.lock().unwrap() = Some(report.clone());
        Ok(report)
    }

    /// The last verification's report, if one ran since start.
    pub fn last_audit_verification(&self) -> Option<Report> {
        self.audit_chain.last.lock().unwrap().clone()
    }

    /// Verify, and raise every problem not raised before: audited, emailed to
    /// administrators and sent to every alert channel.
    pub async fn verify_audit_and_alert(&self) -> Result<Report> {
        let report = self.verify_audit().await?;
        let fresh: Vec<Problem> = {
            let mut alerted = self.audit_chain.alerted.lock().unwrap();
            report.problems.iter().filter(|p| alerted.insert(p.key())).cloned().collect()
        };
        self.raise_audit_problems(&fresh).await;
        Ok(report)
    }

    /// Raise problems with the trail: audited, emailed to administrators, sent to every
    /// alert channel (the caller passes only ones not raised before).
    pub async fn raise_audit_problems(&self, fresh: &[Problem]) {
        if fresh.is_empty() {
            return;
        }
        tracing::error!("❌ The audit trail was tampered with or lost events: {} problem(s).", fresh.len());
        self.audit("system", "audit.tampered", &self.name, json!({ "problems": fresh })).await;
        let alert = crate::alerts::Alert::audit_tampered(self, fresh);
        let (_, emailed) = tokio::join!(self.send_alert(&alert, None), self.email_administrators(&alert.title, &alert.text));
        if let Err(e) = emailed {
            tracing::warn!("⚠️ Couldn't email administrators about the audit trail: {:#}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(id: &str, n: u64, previous: Value) -> Vec<Value> {
        let mut out = Vec::new();
        let mut prev = String::new();
        for seq in 1..=n {
            let action = if seq == 1 { CHAIN_STARTED } else { "auth.login" };
            let details = if seq == 1 { json!({ "previous": previous }) } else { json!({ "n": seq }) };
            let mut e = json!({ "time": 1000 + seq as i64, "actor": "a", "action": action, "target": "t", "outcome": "ok", "client": "", "hex": "h", "details": details, "chain": id, "seq": seq, "prev": prev });
            let hash = event_hash(&e);
            e["hash"] = json!(hash);
            prev = hash;
            out.push(e);
        }
        out
    }

    #[tokio::test]
    async fn stored_events_chain_and_a_removed_one_is_found() {
        let (engine, _dir) = crate::engine::test_engine().await;
        for n in 0..5 {
            engine.audit("alice", "auth.login", "alice", json!({ "n": n, "ratio": 0.5 })).await;
        }
        let report = engine.verify_audit().await.unwrap();
        assert_eq!(report.problems, Vec::<Problem>::new(), "{:?}", report);
        assert_eq!((report.events, report.chains.len()), (6, 1), "a chain_started and five events");

        // A role change starts a new chain that links to the old one.
        engine.audit_chain.new_generation();
        engine.audit("alice", "auth.logout", "alice", json!({})).await;
        let report = engine.verify_audit().await.unwrap();
        assert_eq!(report.problems, Vec::<Problem>::new(), "{:?}", report);
        assert_eq!(report.chains.len(), 2);

        // Remove one event at the storage level, as someone with the key could.
        let page = engine.query_documents(AUDIT_TESSELLATION, &DocumentQuery { filter: Filter::parse(&json!({ "seq": 3 })).unwrap(), sort: Vec::new(), offset: 0, limit: 10, after: None, with_total: false }).await.unwrap();
        let victim = page.documents.iter().find(|d| d.data_json()["action"] == "auth.login").unwrap();
        engine.delete_system_document(AUDIT_TESSELLATION, victim.id).await.unwrap();
        let report = engine.verify_audit().await.unwrap();
        assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
        assert_eq!((report.problems[0].kind.as_str(), report.problems[0].seq), ("missing", 3));
    }

    #[test]
    fn canonical_json_sorts_keys_at_every_level() {
        let a = json!({ "b": 1, "a": { "y": [ { "d": 1, "c": 2 } ], "x": "s" } });
        assert_eq!(String::from_utf8(canonical(&a)).unwrap(), r#"{"a":{"x":"s","y":[{"c":2,"d":1}]},"b":1}"#);
    }

    #[test]
    fn a_whole_trail_verifies() {
        let mut docs = chain("A", 5, Value::Null);
        let head_a = docs[4].clone();
        docs.extend(chain("B", 3, json!({ "chain": "A", "seq": 5, "hash": head_a["hash"] })));
        docs.push(json!({ "time": 1, "action": "auth.login" })); // from before 2.7.2
        let report = verify_documents(&docs, Some(("B", 3)), false, 0);
        assert_eq!(report.problems, Vec::<Problem>::new());
        assert_eq!((report.events, report.unchained, report.chains.len()), (8, 1, 2));
    }

    #[test]
    fn changes_and_removals_are_found() {
        let kinds = |docs: &[Value], head| verify_documents(docs, head, false, 0).problems.iter().map(|p| (p.kind.clone(), p.seq)).collect::<Vec<_>>();

        let mut changed = chain("A", 4, Value::Null);
        changed[2]["actor"] = json!("someone else");
        assert_eq!(kinds(&changed, None), vec![("changed".into(), 3)]);

        let mut removed = chain("A", 4, Value::Null);
        removed.remove(2);
        assert_eq!(kinds(&removed, None), vec![("missing".into(), 3)]);

        // The newest events removed: only the head knows.
        let tail = chain("A", 4, Value::Null)[..2].to_vec();
        assert_eq!(kinds(&tail, Some(("A", 4))), vec![("missing".into(), 3)]);

        // Rehashing a changed event doesn't help: the next one links to the old hash.
        let mut rehashed = chain("A", 4, Value::Null);
        rehashed[1]["actor"] = json!("x");
        let h = event_hash(&rehashed[1]);
        rehashed[1]["hash"] = json!(h);
        assert_eq!(kinds(&rehashed, None), vec![("changed".into(), 3)]);

        // An old chain's last events removed: the next chain says where it continued from.
        let a = chain("A", 5, Value::Null);
        let mut docs = a[..3].to_vec();
        docs.extend(chain("B", 2, json!({ "chain": "A", "seq": 5, "hash": a[4]["hash"] })));
        assert_eq!(kinds(&docs, None), vec![("missing".into(), 4)]);

        // A chain's start gone is expiry unless events never expire.
        let start_gone = chain("A", 4, Value::Null)[2..].to_vec();
        assert!(verify_documents(&start_gone, None, false, 0).problems.is_empty());
        assert!(verify_documents(&start_gone, None, false, 0).chains[0].truncated);
        assert_eq!(verify_documents(&start_gone, None, true, 0).problems[0].kind, "missing");
    }
}
