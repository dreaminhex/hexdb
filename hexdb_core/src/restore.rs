// HexDB Core: point-in-time restore from an S3-compatible store
//
// The other half of `engine::continuous` (see design/point-in-time-restore.md):
// rebuild a data directory as the lattice was at a moment, from the newest
// base shipped at or before it, the WAL segments shipped after that base (the
// last one cut at the moment), the newest catalog journal entry since the
// base's catalog, and every pack file shipped in that history. The folder then
// starts as a hex, as a restored backup does: recovery replays the WAL on top
// of the base's SSTables.
//
// Nothing the store lists is trusted as it is. A 2.7.1 base comes with a sealed
// index of every file (length and SHA-256); the segments form a chain from the
// base to the newest, each name carrying its predecessor and length; every
// pack's length is in the sealed state; and the target can't be later than the
// moment the history proves it holds. Everything is written into a staging
// folder beside the target, under checked names, and renamed into place only
// when all of it checked out. Histories shipped by 2.7.0 still restore, with the
// checks they allow.

use crate::crypt::KeyRing;
use crate::engine::continuous::{parse_journal_name, parse_segment_name, BaseIndex, ShipState, BASE_INDEX, BASE_INDEX_AAD, STATE_AAD};
use crate::objstore::{ObjectStore, StoreConfig};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use crate::wal::RestoreLimit;
use std::path::{Path, PathBuf};

/// What a restore rebuilt.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RestoreReport {
    pub history: String,
    pub base_sequence: u64,
    pub base_created: i64,
    pub segments: usize,
    /// True if the last segment was cut at the target (later commits left out).
    pub cut: bool,
    pub packs: usize,
    /// The moment restored to (epoch milliseconds); None for a 2.7.0 history restored to its newest.
    pub target: Option<i64>,
    /// True when everything was checked against the sealed index, the segment chain and the
    /// state (2.7.1); false for a base shipped by 2.7.0.
    pub verified: bool,
    /// When the catalog journal entry applied was saved, if one was.
    pub catalog_from: Option<i64>,
}

/// A segment in the store: its first sequence number, its predecessor and length (chained
/// names), its object and its size in the listing.
type ListedSegment = (u64, Option<(u64, u64)>, String, u64);

fn when(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).map(|t| t.to_string()).unwrap_or_else(|_| ms.to_string())
}

/// Rebuild `to` (an empty or missing folder) as the lattice was at `until` (epoch
/// milliseconds; None: the latest moment shipped and proven), from `prefix` in the store.
pub async fn restore(store: StoreConfig, prefix: &str, until: Option<i64>, to: &Path, keys: &KeyRing) -> Result<RestoreReport> {
    if to.exists() && std::fs::read_dir(to)?.next().is_some() {
        bail!("{} isn't empty: restore into a new folder", to.display());
    }
    let prefix = prefix.trim_matches('/');
    let store = ObjectStore::new(store)?;
    let states = shipped_states(&store, prefix, keys).await?;
    restore_states(store, prefix, states, until, to, keys).await
}

/// Rebuild `to` (an empty or missing folder) as history `history` was at sequence `seq`:
/// a position a cut across partitions recorded (see `engine::cuts`). Refused unless the
/// history shipped under `prefix` holds every commit up to exactly that position.
pub async fn restore_to_position(store: StoreConfig, prefix: &str, history: &str, seq: u64, to: &Path, keys: &KeyRing) -> Result<RestoreReport> {
    if to.exists() && std::fs::read_dir(to)?.next().is_some() {
        bail!("{} isn't empty: restore into a new folder", to.display());
    }
    let prefix = prefix.trim_matches('/');
    let store = ObjectStore::new(store)?;
    let states = shipped_states(&store, prefix, keys).await?;
    let state = states.into_iter().find(|s| s.history == history).ok_or_else(|| anyhow!("history {} isn't shipped under {}", history, prefix))?;
    let bi = state
        .bases
        .iter()
        .enumerate()
        .filter(|(_, b)| b.indexed && b.sequence <= seq)
        .max_by_key(|(_, b)| b.sequence)
        .map(|(i, _)| i)
        .ok_or_else(|| anyhow!("history {} has no checked base at or before sequence {}", history, seq))?;
    let root = format!("{}/history/{}", prefix, state.history);
    let (store, state) = (&store, &state);
    into_place(to, |staging| async move { rebuild(store, &root, state, bi, RestoreLimit::Seq(seq), true, &staging, keys).await }).await
}

/// Rebuild into a staging folder beside `to`, then rename it into place; the staging folder
/// is removed if the rebuild fails.
async fn into_place<F, Fut>(to: &Path, rebuild: F) -> Result<RestoreReport>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<RestoreReport>>,
{
    let name = to.file_name().and_then(|n| n.to_str()).ok_or_else(|| anyhow!("{} isn't a folder name", to.display()))?;
    let staging = to.with_file_name(format!("{}.restoring-{}", name, ulid::Ulid::generate().to_string().to_ascii_lowercase()));
    std::fs::create_dir_all(&staging).with_context(|| format!("can't create {}", staging.display()))?;
    let report = match rebuild(staging.clone()).await {
        Ok(report) => report,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    if to.exists() {
        std::fs::remove_dir(to).with_context(|| format!("can't replace the empty folder {}", to.display()))?;
    }
    std::fs::rename(&staging, to).with_context(|| format!("can't move the restored data into {}", to.display()))?;
    Ok(report)
}

/// Every history's shipped state under `prefix`.
async fn shipped_states(store: &ObjectStore, prefix: &str, keys: &KeyRing) -> Result<Vec<ShipState>> {
    let mut states: Vec<ShipState> = Vec::new();
    for object in store.list(&format!("{}/history/", prefix)).await? {
        let Some(rest) = object.key.strip_prefix(&format!("{}/history/", prefix)) else { continue };
        let Some((history, "state.hxe")) = rest.split_once('/') else { continue };
        if history.is_empty() || !history.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        let Some(sealed) = store.get(&object.key).await? else { continue };
        let plain = keys.decrypt_any(&sealed, STATE_AAD).context("the shipped state can't be read: is this the lattice's storage key?")?;
        let state: ShipState = serde_json::from_slice(&plain)?;
        if state.history != history {
            bail!("the state under history {} names history {}", history, state.history);
        }
        states.push(state);
    }
    if states.iter().all(|s| s.bases.is_empty()) {
        bail!("there's nothing shipped under {}", prefix);
    }
    Ok(states)
}

/// [`restore`] once the states are read.
async fn restore_states(store: ObjectStore, prefix: &str, states: Vec<ShipState>, until: Option<i64>, to: &Path, keys: &KeyRing) -> Result<RestoreReport> {
    // The target: an explicit moment, or the latest one a history proves.
    // A history proves a moment only once a base is at or before it (a first pass's boundary
    // can come before its base).
    let proving = |s: &ShipState| s.proven_until > 0 && s.bases.iter().any(|b| b.indexed && b.created <= s.proven_until);
    let (target, chosen): (i64, Option<usize>) = match until {
        Some(t) => (t, None),
        None => match states.iter().enumerate().filter(|(_, s)| proving(s)).max_by_key(|(_, s)| s.proven_until) {
            Some((i, s)) => (s.proven_until, Some(i)),
            None => (i64::MAX, None),
        },
    };
    // The newest base at or before the target (in the chosen history, for the latest moment).
    let mut best: Option<(usize, usize)> = None;
    for (si, state) in states.iter().enumerate() {
        if chosen.is_some_and(|c| c != si) {
            continue;
        }
        for (bi, base) in state.bases.iter().enumerate() {
            if base.created <= target && best.is_none_or(|(s, b)| base.created > states[s].bases[b].created) {
                best = Some((si, bi));
            }
        }
    }
    let Some((si, bi)) = best else {
        let oldest = states.iter().flat_map(|s| s.bases.iter().map(|b| b.created)).min().unwrap_or_default();
        bail!("nothing shipped is old enough: the oldest base is from {}", when(oldest));
    };
    let state = states[si].clone();
    let base = state.bases[bi].clone();
    if base.indexed && target > state.proven_until {
        let latest = states.iter().filter(|s| proving(s)).map(|s| s.proven_until).max().unwrap_or(state.proven_until);
        bail!(
            "{} is later than this history can prove it holds ({}): shipping may have been behind or stopped. The latest moment that can be restored is {}; leave out --until for it.",
            when(target),
            when(state.proven_until),
            when(latest)
        );
    }
    let root = format!("{}/history/{}", prefix, state.history);
    // Everything goes into a staging folder beside the target, renamed into place at the end.
    let explicit = until.is_some();
    let (store, state) = (&store, &state);
    into_place(to, |staging| async move { rebuild(store, &root, state, bi, RestoreLimit::Time(target), explicit, &staging, keys).await }).await
}

#[allow(clippy::too_many_arguments)]
async fn rebuild(store: &ObjectStore, root: &str, state: &ShipState, bi: usize, limit: RestoreLimit, explicit: bool, to: &Path, keys: &KeyRing) -> Result<RestoreReport> {
    let base = &state.bases[bi];
    let base_prefix = format!("{}/base/{:020}/", root, base.sequence);

    // The base.
    if base.indexed {
        let sealed = store.get(&format!("{}{}", base_prefix, BASE_INDEX)).await?.ok_or_else(|| anyhow!("the base at sequence {} has no index", base.sequence))?;
        let index: BaseIndex = serde_json::from_slice(&keys.decrypt_any(&sealed, BASE_INDEX_AAD).context("the base's index can't be read")?)?;
        if index.sequence != base.sequence {
            bail!("the base at sequence {} has the index of sequence {}", base.sequence, index.sequence);
        }
        for file in &index.files {
            if file.object.is_empty() || !file.object.bytes().all(|b| b.is_ascii_digit()) {
                bail!("the base's index names an unexpected object '{}'", file.object);
            }
            let bytes = store.get(&format!("{}{}", base_prefix, file.object)).await?.ok_or_else(|| anyhow!("the base is missing {} ({})", file.path, file.object))?;
            if bytes.len() as u64 != file.len || sha256_hex(&bytes) != file.sha256 {
                bail!("the base's copy of {} doesn't match its index", file.path);
            }
            write_new(&to.join(confined(&file.path)?), &bytes)?;
        }
    } else {
        // A 2.7.0 base: its files under their own names, the manifest last.
        let mut manifest = false;
        for object in store.list(&base_prefix).await? {
            let rel = object.key.trim_start_matches(&base_prefix);
            manifest |= rel == crate::engine::backup::BACKUP_MANIFEST;
            let bytes = store.get(&object.key).await?.ok_or_else(|| anyhow!("{} vanished", object.key))?;
            write_new(&to.join(confined(rel)?), &bytes)?;
        }
        if !manifest {
            bail!("the base at sequence {} is incomplete (no manifest)", base.sequence);
        }
    }

    // The segments after the base, in order; the one holding the target is cut there.
    let listed: Vec<ListedSegment> = store
        .list(&format!("{}/wal/", root))
        .await?
        .into_iter()
        .filter_map(|o| {
            let (first, chain) = parse_segment_name(o.key.rsplit('/').next()?)?;
            Some((first, chain, o.key, o.size))
        })
        .collect();
    let segments: Vec<(u64, String, Option<u64>)> = if base.indexed {
        segment_chain(&listed, state.wal_head, base.sequence)?
    } else {
        let mut list: Vec<(u64, String, Option<u64>)> = listed.into_iter().filter(|(f, ..)| *f > base.sequence).map(|(f, _, k, _)| (f, k, None)).collect();
        list.sort();
        list
    };
    let (mut count, mut cut) = (0, false);
    let (mut last_seq, mut last_time) = (base.sequence, base.created);
    for (first, key, len) in segments {
        let bytes = store.get(&key).await?.ok_or_else(|| anyhow!("{} vanished", key))?;
        if len.is_some_and(|l| l != bytes.len() as u64) {
            bail!("the WAL segment starting at sequence {} changed while it was read", first);
        }
        let path = to.join("wal").join(format!("{:020}.wal", first));
        write_new(&path, &bytes)?;
        count += 1;
        let kept = crate::wal::cut_after(&path, keys, limit, base.indexed)?;
        if kept.last_seq > 0 {
            (last_seq, last_time) = (kept.last_seq, kept.last_time);
        }
        if kept.cut {
            cut = true;
            break;
        }
    }
    // A position is restored only if the history holds every commit up to exactly it (a
    // moment's proof is the state's `proven_until`, checked before).
    let target = match limit {
        RestoreLimit::Time(target) => target,
        RestoreLimit::Seq(seq) => {
            if last_seq != seq {
                bail!("history {} is {} {}, not {}: shipping may be behind", state.history, NOT_SHIPPED, last_seq, seq);
            }
            last_time
        }
    };

    // The catalog as of the target: the newest journal entry since the base took its catalog.
    let mut catalog_from = None;
    let mut entries: Vec<(i64, String)> = store
        .list(&format!("{}/catalog/", root))
        .await?
        .into_iter()
        .filter_map(|o| parse_journal_name(o.key.rsplit('/').next()?).map(|t| (t, o.key)))
        .filter(|(t, _)| *t >= base.catalog_at && *t <= target)
        .collect();
    entries.sort();
    if let Some((at, key)) = entries.pop() {
        let bytes = store.get(&key).await?.ok_or_else(|| anyhow!("{} vanished", key))?;
        let path = crate::catalog::Catalog::path(to);
        std::fs::remove_file(&path).ok();
        write_new(&path, &bytes)?;
        catalog_from = Some(at);
    }

    // Every pack the history shipped, checked against the state's lengths.
    let packs_prefix = format!("{}/packs/", root);
    for (name, shipped) in &state.packs {
        let rel = pack_name(name)?;
        let object = format!("{}{}", packs_prefix, name);
        let bytes = if shipped.sealed {
            store.get(&object).await?.ok_or_else(|| anyhow!("pack {} is missing from the store", name))?
        } else {
            let mut pieces = shipped.pieces.clone();
            pieces.sort();
            let mut bytes = Vec::new();
            for offset in pieces {
                if offset != bytes.len() as u64 {
                    bail!("pack {} is missing bytes {}..{} in the store", name, bytes.len(), offset);
                }
                bytes.extend(store.get(&format!("{}.{:012}", object, offset)).await?.ok_or_else(|| anyhow!("a piece of pack {} is missing from the store", name))?);
            }
            bytes
        };
        if bytes.len() as u64 != shipped.len {
            bail!("pack {} is {} bytes in the store, not {}", name, bytes.len(), shipped.len);
        }
        write_new(&to.join("blobs").join(rel), &bytes)?;
    }

    // A history of its own, so replicas and plugins don't take it for the original's.
    let mut catalog = crate::catalog::Catalog::load(to, keys)?.ok_or_else(|| anyhow!("the restored data has no catalog"))?;
    catalog.history_id = ulid::Ulid::generate().to_string();
    catalog.outbound_dispatch_held = true;
    catalog.save(to, keys)?;
    Ok(RestoreReport {
        history: state.history.clone(),
        base_sequence: base.sequence,
        base_created: base.created,
        segments: count,
        cut,
        packs: state.packs.len(),
        target: (explicit || base.indexed).then_some(target),
        verified: base.indexed,
        catalog_from,
    })
}

/// The chained segments from the one after the base up to `head`, oldest first, walked from
/// `head` back: a missing segment, a wrong length or a gap after the base is an error.
fn segment_chain(listed: &[ListedSegment], head: u64, base: u64) -> Result<Vec<(u64, String, Option<u64>)>> {
    let by_first: BTreeMap<u64, (u64, u64, String, u64)> = listed.iter().filter_map(|(f, c, k, size)| c.map(|(prev, len)| (*f, (prev, len, k.clone(), *size)))).collect();
    let mut chain = Vec::new();
    let mut at = head;
    while at > base {
        let (prev, len, key, size) = by_first.get(&at).cloned().ok_or_else(|| anyhow!("the WAL segment starting at sequence {} is missing from the store", at))?;
        if size != len {
            bail!("the WAL segment starting at sequence {} is {} bytes in the store, not {}", at, size, len);
        }
        chain.push((at, key, Some(len)));
        if prev == 0 {
            break;
        }
        at = prev;
    }
    if let Some((first, ..)) = chain.last() {
        if *first > base + 1 && by_first.get(first).is_some_and(|(prev, ..)| *prev == 0) {
            bail!("the WAL segments shipped start at sequence {}, after the base's {}: some are missing", first, base);
        }
    }
    chain.reverse();
    Ok(chain)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// A relative path from the store, as a path under the restore folder: '/' separated
/// components, none empty, `.`, `..`, or holding a separator, drive or NUL.
fn confined(rel: &str) -> Result<PathBuf> {
    let bad = || anyhow!("refusing an unexpected file name from the store: '{}'", rel);
    let parts: Vec<&str> = rel.split('/').collect();
    if rel.is_empty() || parts.len() > 8 {
        return Err(bad());
    }
    let mut path = PathBuf::new();
    for part in parts {
        if part.is_empty() || part == "." || part == ".." || part.len() > 255 || part.chars().any(|c| matches!(c, '\\' | ':' | '\0') || c.is_control()) {
            return Err(bad());
        }
        path.push(part);
    }
    Ok(path)
}

/// A pack's name in the state, `vertex-<n>/<file>`, as a path under `blobs/`.
fn pack_name(name: &str) -> Result<PathBuf> {
    let bad = || anyhow!("refusing an unexpected pack name: '{}'", name);
    let (vertex, file) = name.split_once('/').ok_or_else(bad)?;
    let n = vertex.strip_prefix("vertex-").ok_or_else(bad)?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) || file.is_empty() || file.starts_with('.') || !file.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return Err(bad());
    }
    confined(name)
}

/// Create a new file (never through an existing one) and write it durably.
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path).with_context(|| format!("couldn't create {}", path.display()))?;
    file.write_all(bytes).with_context(|| format!("couldn't write {}", path.display()))?;
    file.sync_all()?;
    Ok(())
}

/// What a restore of a split lattice to a cut rebuilt: one folder per partition.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CutRestoreReport {
    /// The cut restored to, and when partition 0 recorded it (epoch milliseconds).
    pub cut: String,
    pub time: i64,
    /// The latest proven moment used to look up cuts on partition 0. This can be
    /// earlier than the requested time if the Overseer stopped before shipping it.
    pub search_until: i64,
    /// The partition map's epoch when the cut was taken.
    pub epoch: u64,
    /// Each partition's restore, in partition order, into `<to>/partition-N`.
    pub partitions: Vec<(u32, RestoreReport)>,
    /// The hex each partition's folder restores as: the restored map lists only these.
    pub hexes: Vec<(u32, String)>,
    /// Later cuts passed over, and why: a partition hadn't shipped its position (its Overseer
    /// stopped first).
    pub skipped: Vec<String>,
}

/// True if a split lattice shipped under `prefix`: its partitions ship under
/// `<prefix>/partition-N` (see `engine::continuous`), and are restored together to a cut.
pub async fn shipped_split(store: StoreConfig, prefix: &str) -> Result<bool> {
    let store = ObjectStore::new(store)?;
    Ok(!store.list(&format!("{}/partition-0/history/", prefix.trim_matches('/'))).await?.is_empty())
}

/// How far back from the target the cut is looked for first; then everything kept.
const CUT_WINDOWS_MS: [i64; 2] = [60_000, 3_600_000];
/// How many cuts a restore tries, newest first, when a partition didn't ship its position.
const CUT_TRIES: usize = 10;
/// Part of the error for a position a history didn't ship.
const NOT_SHIPPED: &str = "shipped through sequence";

/// Each history covers the interval from its first checked base through its last
/// shipping proof. A successor's base may be after the requested moment.
fn cut_search_base(states: &[ShipState], until: Option<i64>) -> Result<(&ShipState, usize, i64)> {
    let limit = until.unwrap_or(i64::MAX);
    states
        .iter()
        .filter(|s| s.proven_until > 0)
        .filter_map(|state| {
            let target = state.proven_until.min(limit);
            let (bi, _) = state.bases.iter().enumerate()
                .filter(|(_, b)| b.indexed && b.created <= target)
                .max_by_key(|(_, b)| b.created)?;
            Some((state, bi, target))
        })
        .max_by_key(|(state, bi, target)| (*target, state.bases[*bi].created))
        .ok_or_else(|| match until {
            Some(t) => anyhow!("partition 0 has no proven history with a checked base at or before {}", when(t)),
            None => anyhow!("partition 0 has no proven history with a checked base"),
        })
}

/// Rebuild a split lattice, shipped under `<prefix>/partition-N`, at the latest cut at or
/// before `until` (None: the latest partition 0 proves). Restore partition 0 to the latest
/// proven moment at or before that bound to read its `_cuts` offline; then every partition is
/// restored to its position in that cut, into `<to>/partition-N`. Each position must be
/// shipped exactly (`restore_to_position`), or nothing is left in `to`. Commits that were
/// prepared but not decided at the cut are settled by recovery when the hexes start.
pub async fn restore_to_cut(store: StoreConfig, prefix: &str, until: Option<i64>, to: &Path, config: &crate::config::HexConfig, keys: std::sync::Arc<KeyRing>) -> Result<CutRestoreReport> {
    if to.exists() && std::fs::read_dir(to)?.next().is_some() {
        bail!("{} isn't empty: restore into a new folder", to.display());
    }
    let prefix = prefix.trim_matches('/');
    let name = to.file_name().and_then(|n| n.to_str()).context("the target folder has no name")?;
    let scratch = to.with_file_name(format!(".{}.finding-cut-{}", name, ulid::Ulid::generate().to_string().to_ascii_lowercase()));
    let found = async {
        let object_store = ObjectStore::new(store.clone())?;
        let p0 = format!("{}/partition-0", prefix);
        let states = shipped_states(&object_store, &p0, &keys).await?;
        let (state, bi, target) = cut_search_base(&states, until)?;
        let root = format!("{}/history/{}", p0, state.history);
        let (source, ring) = (&object_store, keys.as_ref());
        into_place(&scratch, |staging| async move { rebuild(source, &root, state, bi, RestoreLimit::Time(target), true, &staging, ring).await }).await?;
        let cuts = candidate_cuts(&scratch, target, &object_store, prefix, config, keys.clone()).await?;
        Ok::<_, anyhow::Error>((target, cuts))
    }
    .await;
    let _ = std::fs::remove_dir_all(&scratch);
    let (search_until, candidates) = found.context("partition 0, to find the cut")?;
    let created = !to.exists();
    let mut skipped = Vec::new();
    for (cut, time, epoch, positions) in candidates.into_iter().take(CUT_TRIES) {
        let restored = async {
            let mut partitions = Vec::with_capacity(positions.len());
            for position in &positions {
                let folder = to.join(format!("partition-{}", position.partition));
                let report = restore_to_position(store.clone(), &format!("{}/partition-{}", prefix, position.partition), &position.history, position.seq, &folder, &keys)
                    .await
                    .with_context(|| format!("partition {} at cut {}", position.partition, cut))?;
                partitions.push((position.partition, report));
            }
            let ids: Vec<u32> = positions.iter().map(|p| p.partition).collect();
            let hexes = one_hex_per_partition(to, &ids, config, keys.clone()).await.context("rewriting the restored partition map")?;
            Ok::<_, anyhow::Error>((partitions, hexes))
        }
        .await;
        match restored {
            Ok((partitions, hexes)) => return Ok(CutRestoreReport { cut, time, search_until, epoch, partitions, hexes, skipped }),
            Err(e) => {
                // Nothing half restored: drop the partitions already in place.
                for position in &positions {
                    let _ = std::fs::remove_dir_all(to.join(format!("partition-{}", position.partition)));
                }
                // A position past what its history shipped (its Overseer stopped before shipping
                // it, and its successor ships a history of its own): an earlier cut, then.
                if format!("{:#}", e).contains(NOT_SHIPPED) {
                    skipped.push(format!("{:#}", e));
                    continue;
                }
                if created {
                    let _ = std::fs::remove_dir(to);
                }
                return Err(e);
            }
        }
    }
    if created {
        let _ = std::fs::remove_dir(to);
    }
    bail!("no cut at or before {} is shipped by every partition (tried {}): {}", when(search_until), skipped.len(), skipped.join("; "))
}

/// A restored split lattice comes back with one hex per partition: the hex its folder restores
/// as (its catalog's ID). A split lattice elects an Overseer by a majority of the hexes the map
/// puts in the partition, so a lone restored hex of a three-hex partition could never lead.
/// Partition 0's map is rewritten (epoch + 1) to list only the restored hexes; the other
/// partitions take it from partition 0's system stream, as every map. More hexes are added to
/// each partition afterwards (`PUT /status/partitions`), and copy from its Overseer.
async fn one_hex_per_partition(to: &Path, partitions: &[u32], config: &crate::config::HexConfig, keys: std::sync::Arc<KeyRing>) -> Result<Vec<(u32, String)>> {
    let mut hexes = Vec::with_capacity(partitions.len());
    for p in partitions {
        hexes.push((*p, restored_hex(&to.join(format!("partition-{}", p)), &keys).with_context(|| format!("partition {}", p))?.0.to_string()));
    }
    list_only(&to.join("partition-0"), &hexes, config, keys).await?;
    Ok(hexes)
}

/// The hex a data folder starts as: its catalog's ID and name.
fn restored_hex(folder: &Path, keys: &KeyRing) -> Result<(ulid::Ulid, String)> {
    let catalog = crate::catalog::Catalog::load(folder, keys)?.with_context(|| format!("{} has no catalog", folder.display()))?;
    let id = ulid::Ulid::from_string(&catalog.hex_id).with_context(|| format!("the hex ID in {} doesn't read", folder.display()))?;
    Ok((id, catalog.hex_name))
}

/// For partition 0's part of a split lattice's backup at a cut (`folder`): rewrite its map to
/// list only the hexes that took the parts (from its `backup.json`), as a point-in-time restore
/// does, so one hex started on each part leads its partition. Returns the parts' hexes.
pub async fn restore_map(folder: &Path, config: &crate::config::HexConfig, keys: std::sync::Arc<KeyRing>) -> Result<Vec<(u32, String)>> {
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(folder.join(crate::engine::backup::BACKUP_MANIFEST)).with_context(|| format!("{} isn't a backup", folder.display()))?)?;
    if manifest["cut"]["partition"] != 0 {
        bail!("{} isn't partition 0's part of a backup at a cut", folder.display());
    }
    let parts: Vec<crate::engine::backup::BackupPart> = serde_json::from_value(manifest["cut"]["parts"].clone()).context("the backup doesn't list its parts")?;
    if parts.is_empty() {
        bail!("the backup doesn't list its parts");
    }
    let hexes: Vec<(u32, String)> = parts.into_iter().map(|p| (p.partition, p.hex)).collect();
    list_only(folder, &hexes, config, keys).await?;
    Ok(hexes)
}

/// Commit a map in partition 0's data `folder` (opened offline as the hex it starts as) that
/// lists, for each partition, only the hexes in `hexes` (epoch + 1). The restored lattice
/// also starts with rebalancing halted (a move under way at the cut doesn't go on until an
/// administrator resumes it) and shipping for point-in-time restore off (it would ship into
/// the original's folder): both are turned back on deliberately.
async fn list_only(folder: &Path, hexes: &[(u32, String)], config: &crate::config::HexConfig, keys: std::sync::Arc<KeyRing>) -> Result<()> {
    use crate::engine::{HexDBEngine, HexIdentity};
    let (id, name) = restored_hex(folder, &keys)?;
    let mut config = config.clone();
    config.storage.path = folder.to_string_lossy().into_owned();
    // Offline: no replica will acknowledge.
    config.replication.min_acks = 0;
    // Opened as the hex it restores as, so its saved identity stays the same.
    let identity = HexIdentity { id, name, hex_type: crate::network::discovery::ROLE_OVERSEER.into() };
    let engine = HexDBEngine::open(config, identity, keys).await?;
    let written = async {
        let current = engine.partition_map();
        let mut next = crate::partitioning::PartitionMap { generations: current.generations.clone(), epoch: current.epoch + 1, partitions: current.partitions.clone() };
        for part in &mut next.partitions {
            part.hexes = hexes.iter().filter(|(p, _)| *p == part.id).map(|(_, h)| h.clone()).collect();
        }
        next.validate()?;
        engine.put_system_document(crate::partitioning::PARTITIONS_TESSELLATION, ulid::Ulid::generate(), next.to_document(), None).await?;
        let mut settings = engine.rebalancing().await?;
        settings.paused = true;
        settings.halted = true;
        engine.save_rebalancing(&settings).await?;
        if engine.config_value("backup.continuous.enabled").as_bool() == Some(true) {
            let mut changes = serde_json::Map::new();
            changes.insert("backup.continuous.enabled".into(), serde_json::Value::Bool(false));
            let change = crate::lattice_config::ConfigChange { changes, comment: Some("Restored to a cut: shipping is off until it's turned on again.".into()), base_version: None };
            engine.update_lattice_config("restore", change).await?;
        }
        anyhow::Ok(())
    }
    .await;
    engine.shutdown().await?;
    written
}

type Cut = (String, i64, u64, Vec<crate::engine::CutPosition>);

/// The cuts recorded at or before `target` in the restored partition 0 at `folder`, newest
/// first, that every partition's shipped history looks to cover: a checked base at or before
/// its position, and either a later segment shipped or a moment proven at or after the cut.
/// (Whether a position inside the newest shipped segment is there is known only by reading
/// it, so the restore checks each position exactly and moves on to the next cut if needed.)
/// Looked for in the last minute, then the last hour, then everything kept.
async fn candidate_cuts(folder: &Path, target: i64, store: &ObjectStore, prefix: &str, config: &crate::config::HexConfig, keys: std::sync::Arc<KeyRing>) -> Result<Vec<Cut>> {
    use crate::engine::{HexDBEngine, HexIdentity, CUTS_TESSELLATION};
    let mut config = config.clone();
    config.storage.path = folder.to_string_lossy().into_owned();
    let identity = HexIdentity { id: ulid::Ulid::generate(), name: "restore".into(), hex_type: crate::network::discovery::ROLE_OVERSEER.into() };
    let engine = HexDBEngine::open(config, identity, keys.clone()).await?;
    let found = async {
        let mut states: std::collections::HashMap<u32, Vec<ShipState>> = std::collections::HashMap::new();
        let windows = CUT_WINDOWS_MS.iter().map(|w| Some(ulid::Ulid::from_parts(target.saturating_sub(*w).max(0) as u64, 0))).chain([None]);
        let mut any = false;
        for start in windows {
            let (mut after, mut cuts) = (start, Vec::<Cut>::new());
            loop {
                let page = engine.list_documents(CUTS_TESSELLATION, after, 1000).await?;
                for doc in &page.documents {
                    let data = doc.data_json();
                    let time = data["time"].as_i64().unwrap_or(i64::MAX);
                    if time <= target {
                        let positions = serde_json::from_value(data["positions"].clone()).with_context(|| format!("cut {} doesn't read", doc.id))?;
                        cuts.push((doc.id.to_string(), time, data["epoch"].as_u64().unwrap_or_default(), positions));
                    }
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            any |= !cuts.is_empty();
            cuts.sort_by_key(|c| std::cmp::Reverse(c.1));
            let mut covered = Vec::new();
            for cut in cuts {
                let mut all = true;
                for position in &cut.3 {
                    if let std::collections::hash_map::Entry::Vacant(entry) = states.entry(position.partition) {
                        entry.insert(shipped_states(store, &format!("{}/partition-{}", prefix, position.partition), &keys).await.unwrap_or_default());
                    }
                    let state = states[&position.partition].iter().find(|s| s.history == position.history);
                    all &= state.is_some_and(|s| s.bases.iter().any(|b| b.indexed && b.sequence <= position.seq) && (s.segments_through > position.seq || s.proven_until >= cut.1));
                }
                if all {
                    covered.push(cut);
                }
            }
            if !covered.is_empty() {
                return Ok(covered);
            }
        }
        if any {
            bail!("no cut at or before {} is shipped by every partition: a partition's Overseer stopped before shipping, or shipping is behind", when(target));
        }
        Ok::<_, anyhow::Error>(Vec::new())
    }
    .await;
    engine.shutdown().await?;
    let cuts = found?;
    if cuts.is_empty() {
        bail!(
            "partition 0 holds no cut at or before {}: cuts are taken while the lattice is split (partitioning.cut_interval_ms) and kept as long as the point-in-time retention. To restore one partition by itself, pass --prefix <prefix>/partition-N.",
            when(target)
        );
    }
    Ok(cuts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_search_stays_within_the_requested_and_proven_history() {
        use crate::engine::continuous::Base;
        let history = |created, proven_until| ShipState {
            bases: vec![Base { created, indexed: true, ..Default::default() }],
            proven_until,
            ..Default::default()
        };
        let states = [history(300, 400), history(100, 180), history(200, 190)];
        let target = |until| cut_search_base(&states, until).map(|(s, bi, t)| (s.bases[bi].created, t));
        assert!(target(Some(99)).is_err());
        assert_eq!(target(Some(100)).unwrap(), (100, 100));
        assert_eq!(target(Some(150)).unwrap(), (100, 150));
        assert_eq!(target(Some(250)).unwrap(), (100, 180));
        assert_eq!(target(Some(330)).unwrap(), (300, 330));
        assert_eq!(target(None).unwrap(), (300, 400));
    }

    #[test]
    fn names_from_the_store_stay_inside_the_restore() {
        for good in ["catalog.hxe", "orders/000001.sst", "indexes/orders/by_n.idx", "wal/00000000000000000012.wal"] {
            assert!(confined(good).is_ok(), "{}", good);
        }
        for bad in ["", "../x", "a/../../x", "/etc/passwd", "a//b", "C:\\x", "c:/x", "a/./b", "a\\..\\b", "x\0y"] {
            assert!(confined(bad).is_err(), "{:?}", bad);
        }
        assert!(pack_name("vertex-3/pack-000012.hxp").is_ok());
        for bad in ["vertex-3/../x", "vertex-x/p", "vertex-1/.hidden", "packs/p", "vertex-1/a/b"] {
            assert!(pack_name(bad).is_err(), "{}", bad);
        }
    }

    fn seg(first: u64, prev: u64, len: u64, size: u64) -> ListedSegment {
        (first, Some((prev, len)), format!("wal/{}", first), size)
    }

    #[test]
    fn the_segment_chain_is_complete_or_refused() {
        // Base at 10; segments 11, 21, 31 chained, plus one before the base.
        let listed = vec![seg(1, 0, 5, 5), seg(11, 1, 7, 7), seg(21, 11, 8, 8), seg(31, 21, 9, 9)];
        let firsts: Vec<u64> = segment_chain(&listed, 31, 10).unwrap().iter().map(|s| s.0).collect();
        assert_eq!(firsts, vec![11, 21, 31], "oldest first, nothing from before the base");
        assert!(segment_chain(&listed, 10, 10).unwrap().is_empty(), "nothing after the base");

        // A segment missing from the middle.
        let gap = vec![seg(11, 1, 7, 7), seg(31, 21, 9, 9)];
        assert!(segment_chain(&gap, 31, 10).unwrap_err().to_string().contains("21 is missing"));

        // A segment whose size in the store isn't its chained length.
        let short = vec![seg(11, 1, 7, 7), seg(21, 11, 8, 3)];
        assert!(segment_chain(&short, 21, 10).unwrap_err().to_string().contains("3 bytes"));

        // The chain starts after the base: the segments in between were never shipped.
        let late = vec![seg(21, 0, 8, 8), seg(31, 21, 9, 9)];
        assert!(segment_chain(&late, 31, 10).unwrap_err().to_string().contains("some are missing"));

        // The head itself missing, and 2.7.0 (unchained) names don't count.
        let unchained = vec![(11, None, "wal/11".to_string(), 7)];
        assert!(segment_chain(&unchained, 11, 10).is_err());
    }

    #[test]
    fn written_files_are_new() {
        let dir = std::env::temp_dir().join(format!("hexdb-restore-{}", ulid::Ulid::generate()));
        let path = dir.join("a/b.bin");
        write_new(&path, b"one").unwrap();
        assert!(write_new(&path, b"two").is_err(), "an existing file isn't written through");
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        std::fs::remove_dir_all(&dir).ok();
    }
}
