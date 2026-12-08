//! Partitioning stage 3, step 8: a randomized workload on a lattice of two partitions of
//! three hexes each, with failovers. Workers move money between accounts in different
//! partitions (two-phase commits, each with an Idempotency-Key, retried on uncertain
//! answers through any hex), while each partition's Overseer is killed and brought back.
//! At the end: no money appeared or vanished, every transfer is applied whole or not at
//! all, none twice, and every one that was answered 200 is there.
//!
//! Partitioning stage 5: with `HEXDB_TEST_S3_ENDPOINT` set, the partitions also ship their
//! history and take a cut every 200 ms. Afterwards the lattice is restored to the cuts at
//! three moments of the run; each restored lattice, started as one hex per partition, must
//! balance its books too and hold every transfer answered 200 well before its cut.
//!
//! Ignored by default (minutes long): the scheduled `soak` workflow runs it. Locally:
//! `cargo test -p hexdb_tests --test partition_soak -- --ignored --nocapture`, with
//! `SOAK_SECONDS` (default 180) for how long the workload runs.

use anyhow::{bail, Result};
use hexdb_core::objstore::{ObjectStore, StoreConfig};
use hexdb_tests::{ApiResponse, TestOptions, TestServer, TEST_ADMIN_PASSWORD, TEST_ENCRYPTION_KEY};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const ACCOUNTS_PER_PARTITION: usize = 8;
const START_BALANCE: i64 = 1_000;
const WORKERS: usize = 4;
/// Hexes 0-2 form partition 0, 3-5 partition 1.
const HEXES: usize = 6;

/// Where the partitions ship their history, when a test store is configured (as in point_in_time.rs).
fn store_config() -> Option<StoreConfig> {
    let endpoint = std::env::var("HEXDB_TEST_S3_ENDPOINT").ok()?;
    Some(StoreConfig {
        endpoint,
        bucket: "hexdb-pitr-tests".into(),
        region: "us-east-1".into(),
        access_key_id: std::env::var("HEXDB_TEST_S3_KEY").unwrap_or_else(|_| "rustfsadmin".into()),
        secret_access_key: std::env::var("HEXDB_TEST_S3_SECRET").unwrap_or_else(|_| "rustfsadmin".into()),
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn wait_until(timeout: Duration, what: &str, mut check: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if check().unwrap_or(false) {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("timed out waiting for {}", what);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// A small, seeded random source (the seed is printed, so a failure can be replayed).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn hex(ports: &[u16], i: usize) -> TestOptions {
    TestOptions {
        lattice: Some(format!("soak-{}", ports[0])),
        discovery_port: Some(ports[i]),
        peers: ports.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, p)| format!("127.0.0.1:{}", p)).collect(),
        // Hex 0 leads at the start; hex 3 is partition 1's first choice.
        ram_mb: Some(match i {
            0 => 4096,
            3 => 2048,
            _ => 1024,
        }),
        discovery_interval_seconds: Some(1),
        // A write is kept by a replica before it's acknowledged, so killing an Overseer
        // loses nothing acknowledged (without it, a failover can lose one partition's part
        // of a committed transfer: replication is asynchronous by default).
        extra_toml: "\n[partitioning]\nenabled = true\ncut_interval_ms = 200\n\n[replication]\nmin_acks = 1\n".into(),
        ..Default::default()
    }
}

fn role(server: &TestServer) -> Result<String> {
    Ok(server.request(Method::GET, "/status", None, &[])?.body["hex_type"].as_str().unwrap_or_default().to_string())
}

/// The hex leading `partition`, if one of its hexes says so.
fn overseer_of(servers: &[Mutex<TestServer>], partition: usize) -> Option<usize> {
    (partition * 3..partition * 3 + 3).find(|i| servers[*i].lock().ok().and_then(|s| role(&s).ok()).as_deref() == Some("Overseer"))
}

/// Send `body` to any running hex, trying others on a refused connection.
fn send(servers: &[Mutex<TestServer>], rng: &mut Rng, method: Method, path: &str, body: Option<&Value>, headers: &[(&str, &str)]) -> Result<hexdb_tests::ApiResponse> {
    let mut last = None;
    for _ in 0..HEXES * 2 {
        let i = rng.below(HEXES);
        let Ok(server) = servers[i].try_lock() else { continue };
        match server.request(method.clone(), path, body, headers) {
            Ok(res) => return Ok(res),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no hex free to ask")))
}

#[test]
#[ignore = "minutes long: run by the scheduled soak workflow"]
fn transfers_across_partitions_survive_failovers() -> Result<()> {
    let seconds: u64 = std::env::var("SOAK_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(180);
    let seed = std::env::var("SOAK_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1);
    println!("soak: {} s, seed {}", seconds, seed);

    let ports: Vec<u16> = (0..HEXES).map(|_| TestServer::free_port()).collect::<Result<_>>()?;
    let mut started = Vec::new();
    for i in 0..HEXES {
        started.push(TestServer::start_with(hex(&ports, i))?);
    }
    wait_until(Duration::from_secs(60), "hex 0 to lead", || Ok(role(&started[0])? == "Overseer"))?;
    let mut ids = Vec::new();
    for server in &started {
        ids.push(server.request(Method::GET, "/status", None, &[])?.body["id"].as_str().unwrap_or_default().to_string());
    }
    let map = json!([
        { "id": 0, "slices": (0..32).collect::<Vec<u32>>(), "hexes": ids[0..3] },
        { "id": 1, "slices": (32..64).collect::<Vec<u32>>(), "hexes": ids[3..6] },
    ]);
    let res = started[0].request(Method::PUT, "/status/partitions", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "partitions": map })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    let servers: Vec<Mutex<TestServer>> = started.into_iter().map(Mutex::new).collect();
    wait_until(Duration::from_secs(90), "an Overseer in each partition", || Ok(overseer_of(&servers, 0).is_some() && overseer_of(&servers, 1).is_some()))?;

    // Shipping for point-in-time restore, lattice-wide, when a store is configured.
    let store = store_config();
    let prefix = format!("soak-{}", seed);
    if let Some(config) = &store {
        tokio::runtime::Runtime::new()?.block_on(ObjectStore::new(config.clone())?.ensure_bucket())?;
        let changes = json!({
            "backup.continuous.enabled": true,
            "backup.continuous.endpoint": config.endpoint,
            "backup.continuous.bucket": config.bucket,
            "backup.continuous.prefix": prefix,
            "backup.continuous.access_key_id": config.access_key_id,
            "backup.continuous.secret_access_key": config.secret_access_key,
            "backup.continuous.max_lag_seconds": 10,
        });
        let leader = overseer_of(&servers, 0).unwrap_or(0);
        let res = servers[leader].lock().unwrap().request(Method::PUT, "/config", Some(&json!({ "changes": changes, "comment": "soak shipping" })), &[])?;
        assert!(res.status.is_success(), "{}", res.body);
        println!("soak: shipping to {}/{}", config.bucket, prefix);
    }

    // Accounts: inserted through each partition's Overseer, so they land in its partition.
    let mut accounts: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    for (partition, list) in accounts.iter_mut().enumerate() {
        let leader = overseer_of(&servers, partition).unwrap_or(partition * 3);
        let server = servers[leader].lock().unwrap();
        for _ in 0..ACCOUNTS_PER_PARTITION {
            // A new Overseer answers 503 while it collects its slices: wait for it.
            let mut res = server.request(Method::POST, "/accounts", Some(&json!({ "balance": START_BALANCE })), &[])?;
            let deadline = Instant::now() + Duration::from_secs(60);
            while res.status == 503 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(500));
                res = server.request(Method::POST, "/accounts", Some(&json!({ "balance": START_BALANCE })), &[])?;
            }
            assert_eq!(res.status, 201, "{}", res.body);
            list.push(res.body["id"].as_str().unwrap_or_default().to_string());
        }
    }

    let stop = AtomicBool::new(false);
    // Each transfer answered 200: its key, when and how (for tracing a failure in the logs),
    // and when it was answered (epoch millis).
    let confirmed: Mutex<Vec<(String, String, i64)>> = Mutex::new(Vec::new());
    // Moments of the run a restore goes back to.
    let mut moments = Vec::new();
    let attempts = AtomicU64::new(0);
    let failovers = AtomicU64::new(0);
    std::thread::scope(|scope| -> Result<()> {
        // Chaos: every 20 seconds, kill one partition's Overseer, wait for another hex of
        // it to take over, and bring the old one back as a replica.
        let chaos = scope.spawn(|| -> Result<()> {
            let mut rng = Rng(seed ^ 0x9e37_79b9_7f4a_7c15);
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(20));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let partition = rng.below(2);
                let Some(leader) = overseer_of(&servers, partition) else { continue };
                servers[leader].lock().unwrap().kill();
                let others: Vec<usize> = (partition * 3..partition * 3 + 3).filter(|i| *i != leader).collect();
                wait_until(Duration::from_secs(90), "a new Overseer after a kill", || {
                    Ok(others.iter().any(|i| servers[*i].lock().ok().and_then(|s| role(&s).ok()).as_deref() == Some("Overseer")))
                })?;
                std::thread::sleep(Duration::from_secs(3));
                servers[leader].lock().unwrap().launch()?;
                failovers.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        });

        let mut workers = Vec::new();
        for w in 0..WORKERS {
            let (servers, accounts, stop, confirmed, attempts) = (&servers, &accounts, &stop, &confirmed, &attempts);
            workers.push(scope.spawn(move || {
                let mut rng = Rng(seed.wrapping_add(w as u64 + 1).wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    attempts.fetch_add(1, Ordering::Relaxed);
                    let (from_p, to_p) = if rng.below(2) == 0 { (0, 1) } else { (1, 0) };
                    let from = &accounts[from_p][rng.below(ACCOUNTS_PER_PARTITION)];
                    let to = &accounts[to_p][rng.below(ACCOUNTS_PER_PARTITION)];
                    let amount = 1 + rng.below(50) as i64;
                    let key = format!("w{}-{}-{}", w, n, seed);
                    // Read both accounts with their versions; a transfer that can't read moves on.
                    let read = |rng: &mut Rng, id: &str| -> Option<(i64, u64)> {
                        let res = send(servers, rng, Method::GET, &format!("/accounts/{}", id), None, &[]).ok()?;
                        let version = res.headers.get("etag")?.to_str().ok()?.trim_matches('"').parse().ok()?;
                        Some((res.body["balance"].as_i64()?, version))
                    };
                    let (Some((fb, fv)), Some((tb, tv))) = (read(&mut rng, from), read(&mut rng, to)) else { continue };
                    let tx = json!({ "operations": [
                        { "op": "patch", "tessellation": "accounts", "id": from, "data": { "balance": fb - amount }, "if_version": fv },
                        { "op": "patch", "tessellation": "accounts", "id": to, "data": { "balance": tb + amount }, "if_version": tv },
                        { "op": "insert", "tessellation": "transfers", "data": { "key": key, "from": from, "to": to, "amount": amount } },
                    ] });
                    // Retry the same key while the answer is uncertain: it's applied once at most.
                    for _ in 0..20 {
                        match send(servers, &mut rng, Method::POST, "/transactions", Some(&tx), &[("Idempotency-Key", key.as_str())]) {
                            Ok(res) if res.status == 200 => {
                                let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
                                let detail = format!("answered at unix {:.3}: {} (p{}) -> {} (p{}), {}; {}", at, from, from_p, to, to_p, amount, res.body);
                                confirmed.lock().unwrap().push((key.clone(), detail, now_ms()));
                                break;
                            }
                            // Refused (a version moved on, a hold): definitely not applied.
                            Ok(res) if res.status.is_client_error() && !res.body.to_string().contains("being finished") => break,
                            _ => std::thread::sleep(Duration::from_millis(500)),
                        }
                    }
                }
            }));
        }

        for _ in 0..3 {
            std::thread::sleep(Duration::from_secs(seconds) / 4);
            moments.push(now_ms());
        }
        std::thread::sleep(Duration::from_secs(seconds) / 4);
        stop.store(true, Ordering::Relaxed);
        for worker in workers {
            worker.join().map_err(|_| anyhow::anyhow!("a worker panicked"))?;
        }
        chaos.join().map_err(|_| anyhow::anyhow!("the chaos thread panicked"))??;
        Ok(())
    })?;

    // Every hex running again, an Overseer in each partition, then the books must balance
    // once recovery has finished whatever the failovers left.
    for server in &servers {
        let mut server = server.lock().unwrap();
        if !server.is_running() {
            server.launch()?;
        }
    }
    wait_until(Duration::from_secs(120), "an Overseer in each partition at the end", || Ok(overseer_of(&servers, 0).is_some() && overseer_of(&servers, 1).is_some()))?;
    let confirmed = confirmed.into_inner().unwrap();
    println!(
        "soak: {} transfers tried, {} answered 200, {} failovers",
        attempts.load(Ordering::Relaxed),
        confirmed.len(),
        failovers.load(Ordering::Relaxed)
    );
    assert!(failovers.load(Ordering::Relaxed) > 0 || seconds < 30, "no failover happened");
    let live = |partition: usize, path: &str| -> Result<ApiResponse> {
        let leader = overseer_of(&servers, partition).ok_or_else(|| anyhow::anyhow!("partition {} has no Overseer", partition))?;
        let res = servers[leader].lock().unwrap().request(Method::GET, path, None, &[("x-hexdb-partition-local", "1")]);
        res
    };
    let all: Vec<(String, String)> = confirmed.iter().map(|(k, d, _)| (k.clone(), d.clone())).collect();
    settle(&live, &accounts, &all).map_err(|e| anyhow::anyhow!("{:#} (seed {})", e, seed))?;
    let Some(config) = store else { return Ok(()) };

    // Stage 5: restore to the cut at each moment. First let shipping pass the last moment.
    let last_moment = *moments.last().unwrap_or(&0);
    let shipped = wait_until(Duration::from_secs(180), "shipping past the last moment", || {
        Ok((0..2).all(|p| live(p, "/backups/continuous").is_ok_and(|r| r.body["latest_restorable"].as_i64().unwrap_or(0) > last_moment + 1000)))
    });
    if let Err(e) = shipped {
        println!("soak: {:#}; restoring anyway", e);
    }
    let lattice = format!("soak-{}", ports[0]);
    let dir = servers[0].lock().unwrap().dir().to_path_buf();
    let hex_config = hexdb_core::config::load_config_from(Some(&dir.join("hexdb.toml")))?;
    for server in &servers {
        let _ = server.lock().unwrap().stop();
    }
    let keys = std::sync::Arc::new(hexdb_core::crypt::KeyRing::new(&hexdb_core::crypt::decode_encryption_key(TEST_ENCRYPTION_KEY)?, &[]));
    let mut restored_ok = 0;
    for (n, moment) in moments.iter().enumerate() {
        let to = dir.join(format!("restored-{}", n));
        let report = match tokio::runtime::Runtime::new()?.block_on(hexdb_core::restore::restore_to_cut(config.clone(), &prefix, Some(*moment), &to, &hex_config, keys.clone())) {
            Ok(report) => report,
            Err(e) => bail!("restoring to the cut at moment {} ({}) failed: {:#} (seed {})", n, moment, e, seed),
        };
        println!("soak: moment {}: cut {} at {} (asked {}; {} later cut(s) passed over), hexes {:?}", n, report.cut, report.time, moment, report.skipped.len(), report.hexes);
        // One hex per partition, on the restored folders, as one lattice.
        let rports = [TestServer::free_port()?, TestServer::free_port()?];
        let mut restored = Vec::new();
        for (i, partition) in [0u32, 1].iter().enumerate() {
            let options = TestOptions {
                lattice: Some(lattice.clone()),
                discovery_port: Some(rports[i]),
                peers: vec![format!("127.0.0.1:{}", rports[1 - i])],
                discovery_interval_seconds: Some(1),
                extra_toml: "\n[partitioning]\nenabled = true\n".into(),
                ..Default::default()
            };
            let mut server = TestServer::start_with(options)?;
            server.stop()?;
            std::fs::remove_dir_all(server.data_dir())?;
            std::fs::rename(to.join(format!("partition-{}", partition)), server.data_dir())?;
            server.launch()?;
            restored.push(server);
        }
        wait_until(Duration::from_secs(120), "each restored partition to elect its hex", || Ok(role(&restored[0])? == "Overseer" && role(&restored[1])? == "Overseer"))?;
        let read = |partition: usize, path: &str| restored[partition].request(Method::GET, path, None, &[("x-hexdb-partition-local", "1")]);
        // Transfers answered 200 well before the cut was recorded are in it.
        let before: Vec<(String, String)> = confirmed.iter().filter(|(_, _, at)| *at < report.time - 3000).map(|(k, d, _)| (k.clone(), d.clone())).collect();
        settle(&read, &accounts, &before).map_err(|e| anyhow::anyhow!("the lattice restored to cut {} (moment {}): {:#} (seed {})", report.cut, n, e, seed))?;
        restored_ok += 1;
    }
    println!("soak: {} restores to cuts balance", restored_ok);
    Ok(())
}

/// Wait (up to 3 minutes) for the books to balance, as recovery finishes what's left.
fn settle(read: &dyn Fn(usize, &str) -> Result<ApiResponse>, accounts: &[Vec<String>; 2], confirmed: &[(String, String)]) -> Result<()> {
    let mut last = String::new();
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        match check_books(read, accounts, confirmed) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() < deadline => {
                last = format!("{:#}", e);
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(e) => bail!("{:#} (earlier: {})", e, last),
        }
    }
}

/// The invariants: each transfer at most once; each account's balance is its start plus
/// what the transfers moved (so none is applied in half); the total never changes; every
/// transfer answered 200 is there.
fn check_books(read: &dyn Fn(usize, &str) -> Result<ApiResponse>, accounts: &[Vec<String>; 2], confirmed: &[(String, String)]) -> Result<()> {
    // Each partition's transfers from its own Overseer, page by page (a merged list pages
    // only through the first 1,000).
    let mut transfers = Vec::new();
    for partition in 0..2 {
        let mut after: Option<String> = None;
        loop {
            let path = match &after {
                Some(a) => format!("/transfers?limit=1000&after={}", a),
                None => "/transfers?limit=1000".to_string(),
            };
            let res = read(partition, &path)?;
            if res.status != 200 {
                bail!("reading partition {}'s transfers: {} {}", partition, res.status, res.body);
            }
            transfers.extend(res.body["documents"].as_array().cloned().unwrap_or_default());
            match res.body["next"].as_str() {
                Some(next) => after = Some(next.to_string()),
                None => break,
            }
        }
    }
    let mut keys = HashSet::new();
    let mut delta: HashMap<String, i64> = HashMap::new();
    for t in &transfers {
        let key = t["key"].as_str().unwrap_or_default().to_string();
        if !keys.insert(key.clone()) {
            bail!("transfer {} is applied twice", key);
        }
        let amount = t["amount"].as_i64().unwrap_or_default();
        *delta.entry(t["from"].as_str().unwrap_or_default().to_string()).or_default() -= amount;
        *delta.entry(t["to"].as_str().unwrap_or_default().to_string()).or_default() += amount;
    }
    // Every problem at once, so one failed run can be traced in the logs.
    let mut problems: Vec<String> = confirmed
        .iter()
        .filter(|(key, _)| !keys.contains(key))
        .map(|(key, detail)| format!("transfer {} was answered 200 but isn't there ({})", key, detail))
        .collect();
    let mut total = 0;
    // Balances from their partition's Overseer, like the transfers: a replica may still be
    // catching up (one whose vote binds to a candidate stops copying for a while).
    for (partition, id) in accounts.iter().enumerate().flat_map(|(p, ids)| ids.iter().map(move |id| (p, id))) {
        let res = read(partition, &format!("/accounts/{}", id))?;
        let balance = res.body["balance"].as_i64().ok_or_else(|| anyhow::anyhow!("account {}: {} {}", id, res.status, res.body))?;
        let expected = START_BALANCE + delta.get(id).copied().unwrap_or(0);
        if balance != expected {
            problems.push(format!("account {} (p{}) holds {}, but its transfers make it {} (a transfer applied in half)", id, partition, balance, expected));
        }
        total += balance;
    }
    let want = START_BALANCE * (2 * ACCOUNTS_PER_PARTITION) as i64;
    if total != want {
        problems.push(format!("the total is {}, not {}", total, want));
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("
"));
    }
    println!("soak: books balance ({} transfers applied)", transfers.len());
    Ok(())
}
