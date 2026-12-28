//! Point-in-time restore: the Overseer ships to an S3-compatible store, and a
//! restore rebuilds the lattice as it was at a chosen moment, documents and
//! file content included. Runs when HEXDB_TEST_S3_ENDPOINT names a store (with
//! HEXDB_TEST_S3_KEY and HEXDB_TEST_S3_SECRET): `docker run -p 9000:9000
//! rustfs/rustfs` locally, a service in CI.

use anyhow::{bail, Result};
use hexdb_core::objstore::{ObjectStore, StoreConfig};
use hexdb_tests::{TestOptions, TestServer, TEST_ADMIN_PASSWORD, TEST_ENCRYPTION_KEY};
use reqwest::Method;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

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

fn status(server: &TestServer) -> Result<Value> {
    Ok(server.request(Method::GET, "/backups/continuous", None, &[])?.body)
}

/// Wait until shipping has moved past `after` (segments shipped through a higher sequence).
fn wait_shipped(server: &TestServer, after: u64) -> Result<u64> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let s = status(server)?;
        let through = s["shipped_through"].as_u64().unwrap_or(0);
        if through > after && s["last_base"].is_object() {
            return Ok(through);
        }
        if Instant::now() > deadline {
            bail!("shipping didn't move past {}: {}", after, s);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn ids(server: &TestServer) -> Result<Vec<i64>> {
    let res = server.request(Method::POST, "/orders/_query", Some(&json!({ "limit": 1000, "sort": [{ "field": "n" }] })), &[])?;
    Ok(res.body["documents"].as_array().cloned().unwrap_or_default().iter().filter_map(|d| d["n"].as_i64()).collect())
}

/// Restore into a fresh server's data folder and start it on that.
fn restored(config: &StoreConfig, prefix: &str, until: Option<i64>) -> Result<TestServer> {
    let mut server = TestServer::start()?;
    server.stop()?;
    std::fs::remove_dir_all(server.data_dir())?;
    let keys = hexdb_core::crypt::KeyRing::new(&hexdb_core::crypt::decode_encryption_key(TEST_ENCRYPTION_KEY)?, &[]);
    let report = tokio::runtime::Runtime::new()?.block_on(hexdb_core::restore::restore(config.clone(), prefix, until, &server.data_dir(), &keys))?;
    assert!(report.segments > 0, "{:?}", report);
    assert!(report.catalog_from.is_some(), "the post-base catalog journal must be applied: {:?}", report);
    let catalog = hexdb_core::catalog::Catalog::load(&server.data_dir(), &keys)?.unwrap();
    assert!(catalog.outbound_dispatch_held, "a point-in-time restore holds integration delivery");
    // Started, the hex turns that into a replicated hold an administrator releases; a
    // restart keeps it.
    server.launch()?;
    for _ in 0..2 {
        let delivery = server.request(Method::GET, "/integrations/delivery/0", None, &[])?;
        assert_eq!(delivery.status, 200, "{}", delivery.body);
        assert!(delivery.body["status"]["control"]["hold"]["reason"].is_string(), "{}", delivery.body);
        server.restart()?;
    }
    assert!(!hexdb_core::catalog::Catalog::load(&server.data_dir(), &keys)?.unwrap().outbound_dispatch_held, "the hold moved to the replicated control record");
    Ok(server)
}

#[test]
fn ships_and_restores_to_a_moment() -> Result<()> {
    let Some(config) = store_config() else { return Ok(()) };
    tokio::runtime::Runtime::new()?.block_on(ObjectStore::new(config.clone())?.ensure_bucket())?;
    let prefix = format!("t-{}", ulid::Ulid::generate().to_string().to_ascii_lowercase());

    let server = TestServer::start()?;
    let changes = json!({
        "backup.continuous.enabled": true,
        "backup.continuous.endpoint": config.endpoint,
        "backup.continuous.bucket": config.bucket,
        "backup.continuous.prefix": prefix,
        "backup.continuous.access_key_id": config.access_key_id,
        "backup.continuous.secret_access_key": config.secret_access_key,
        "backup.continuous.max_lag_seconds": 10,
    });
    let res = server.request(Method::PUT, "/config", Some(&json!({ "changes": changes, "comment": "point-in-time test" })), &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    assert!(server.request(Method::POST, "/tessellations", Some(&json!({ "name": "media", "kind": "files" })), &[])?.status.is_success());

    // A base first (shipping just started), then a first batch with a file.
    let through = wait_shipped(&server, 0)?;
    assert!(server.request(Method::POST, "/tessellations", Some(&json!({ "name": "after_base" })), &[])?.status.is_success());
    for n in 0..5 {
        server.insert("orders", &json!({ "n": n }))?;
    }
    let first: Vec<u8> = (0..400_000u32).map(|i| (i % 253) as u8).collect();
    assert!(server.send_bytes(Method::PUT, "/media/_files/first.bin", first.clone(), &[])?.status.is_success());
    let through = wait_shipped(&server, through)?;
    std::thread::sleep(Duration::from_millis(1500));
    let moment = jiff::Timestamp::now().as_millisecond();
    std::thread::sleep(Duration::from_millis(1500));

    // A second batch after the moment.
    for n in 5..9 {
        server.insert("orders", &json!({ "n": n }))?;
    }
    let second = vec![7u8; 300_000];
    assert!(server.send_bytes(Method::PUT, "/media/_files/second.bin", second.clone(), &[])?.status.is_success());
    wait_shipped(&server, through)?;
    assert!(status(&server)?["last_error"].is_null(), "{}", status(&server)?);

    // At the moment: the first batch and its file, nothing after.
    let then = restored(&config, &prefix, Some(moment))?;
    assert_eq!(ids(&then)?, vec![0, 1, 2, 3, 4]);
    let (code, _, bytes) = then.get_bytes("/media/_files/first.bin", &[])?;
    assert_eq!(code.as_u16(), 200);
    assert!(bytes == first, "the first file, byte for byte");
    assert_eq!(then.get_bytes("/media/_files/second.bin", &[])?.0.as_u16(), 404);
    // A restored lattice ships into the same prefix under a history of its own, and the newest
    // moment is the most recently proven history's. Stopped here, so it's the original's below.
    drop(then);

    // The newest moment: everything.
    let now = restored(&config, &prefix, None)?;
    assert_eq!(ids(&now)?, (0..9).collect::<Vec<_>>());
    let (code, _, bytes) = now.get_bytes("/media/_files/second.bin", &[])?;
    assert_eq!(code.as_u16(), 200);
    assert!(bytes == second, "the second file, byte for byte");

    // The history drill restores the newest moment in a child process and reads it back.
    let started = server.request(Method::POST, "/backups/drill/history", None, &[])?;
    assert_eq!(started.status.as_u16(), 202, "{}", started.body);
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    let drill = loop {
        let state = server.request(Method::GET, "/backups/drill", None, &[])?.body;
        if state["running"] == false && state["history"]["outcome"].is_string() {
            break state;
        }
        assert!(std::time::Instant::now() < deadline, "no history drill: {}", state);
        std::thread::sleep(Duration::from_millis(500));
    };
    assert_eq!(drill["history"]["outcome"], "ok", "{}", drill);
    assert_eq!(drill["history"]["report"]["tessellations"]["orders"], 9, "{}", drill);
    Ok(())
}

/// A hex of a two-hex lattice with partitioning on, cutting every 200 ms.
fn lattice_hex(ports: &[u16], i: usize) -> TestOptions {
    TestOptions {
        lattice: Some(format!("pitr-cuts-{}", ports[0])),
        discovery_port: Some(ports[i]),
        peers: ports.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, p)| format!("127.0.0.1:{}", p)).collect(),
        discovery_interval_seconds: Some(1),
        extra_toml: "\n[partitioning]\nenabled = true\ncut_interval_ms = 200\n".into(),
        ..Default::default()
    }
}

fn wait_for(what: &str, mut check: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !check().unwrap_or(false) {
        if Instant::now() > deadline {
            bail!("timed out waiting for {}", what);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

/// Stage 5: a split lattice restores to one cut, so a commit across partitions is in every
/// partition or in none, and nothing after the moment asked for is in any.
#[test]
fn a_split_lattice_restores_to_one_cut() -> Result<()> {
    let Some(config) = store_config() else { return Ok(()) };
    tokio::runtime::Runtime::new()?.block_on(ObjectStore::new(config.clone())?.ensure_bucket())?;
    let prefix = format!("t-{}", ulid::Ulid::generate().to_string().to_ascii_lowercase());

    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let mut a = TestServer::start_with(lattice_hex(&ports, 0))?;
    let mut b = TestServer::start_with(lattice_hex(&ports, 1))?;
    let role = |s: &TestServer| -> Result<String> { Ok(s.request(Method::GET, "/status", None, &[])?.body["hex_type"].as_str().unwrap_or_default().to_string()) };
    wait_for("one Overseer and a replica", || Ok(role(&a)? == "Overseer" && role(&b)? != "Overseer"))?;
    let id = |s: &TestServer| -> Result<String> { Ok(s.request(Method::GET, "/status", None, &[])?.body["id"].as_str().unwrap_or_default().to_string()) };
    let map = json!([
        { "id": 0, "slices": (0..32).collect::<Vec<u32>>(), "hexes": [id(&a)?] },
        { "id": 1, "slices": (32..64).collect::<Vec<u32>>(), "hexes": [id(&b)?] },
    ]);
    let res = a.request(Method::PUT, "/status/partitions", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "partitions": map })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    wait_for("B to lead partition 1", || Ok(b.request(Method::GET, "/status/partitions", None, &[])?.body["this_hex"] == 1 && role(&b)? == "Overseer"))?;

    let changes = json!({
        "backup.continuous.enabled": true,
        "backup.continuous.endpoint": config.endpoint,
        "backup.continuous.bucket": config.bucket,
        "backup.continuous.prefix": prefix,
        "backup.continuous.access_key_id": config.access_key_id,
        "backup.continuous.secret_access_key": config.secret_access_key,
        "backup.continuous.max_lag_seconds": 10,
    });
    let res = a.request(Method::PUT, "/config", Some(&json!({ "changes": changes, "comment": "cut restore test" })), &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    wait_shipped(&a, 0)?;
    wait_shipped(&b, 0)?;

    // One account in each partition: an insert's ID lands in the receiving hex's partition.
    let account = |s: &TestServer, low: bool| -> Result<String> {
        let res = s.request(Method::POST, "/accounts", Some(&json!({ "n": 0 })), &[])?;
        assert_eq!(res.status, 201, "{}", res.body);
        let id: ulid::Ulid = res.body["id"].as_str().unwrap_or_default().parse()?;
        assert_eq!(hexdb_core::slicing::slice_of("accounts", id) < 32, low, "an account landed in the wrong partition");
        Ok(id.to_string())
    };
    let (low, high) = (account(&a, true)?, account(&b, false)?);
    // Each transaction sets the same counter on both: a restore that splits one shows it.
    let set = |n: i64| -> Result<()> {
        let tx = json!({ "operations": [
            { "op": "patch", "tessellation": "accounts", "id": low, "data": { "n": n } },
            { "op": "patch", "tessellation": "accounts", "id": high, "data": { "n": n } },
        ] });
        let res = a.request(Method::POST, "/transactions", Some(&tx), &[])?;
        assert!(res.status.is_success(), "{}", res.body);
        for i in 0..2 {
            assert!(!res.body["results"][i]["version"].is_null(), "{}", res.body);
        }
        Ok(())
    };
    for n in 1..=10 {
        set(n)?;
    }
    // The first cut recorded after the writes might already have held its positions
    // during the last transfer. The next one includes it, even on a slow server.
    let next_cut = |after: i64| -> Result<i64> {
        let mut last = 0;
        wait_for("a new recorded cut", || {
            last = status(&a)?["cuts"]["last"].as_i64().unwrap_or(0);
            Ok(last > after)
        })?;
        Ok(last)
    };
    let first = next_cut(jiff::Timestamp::now().as_millisecond())?;
    let included = next_cut(first)?;
    let moment = jiff::Timestamp::now().as_millisecond();
    next_cut(moment)?;
    for n in 11..=15 {
        set(n)?;
    }
    // The start of a shipped segment alone doesn't prove the requested time.
    wait_for("both partitions to ship past the target", || {
        Ok(status(&a)?["latest_restorable"].as_i64().unwrap_or(0) > moment && status(&b)?["latest_restorable"].as_i64().unwrap_or(0) > moment)
    })?;

    // Restore both partitions to the latest cut at or before the moment.
    let to = a.dir().join("restored");
    let hex_config = hexdb_core::config::load_config_from(Some(&a.dir().join("hexdb.toml")))?;
    let keys = std::sync::Arc::new(hexdb_core::crypt::KeyRing::new(&hexdb_core::crypt::decode_encryption_key(TEST_ENCRYPTION_KEY)?, &[]));
    let runtime = tokio::runtime::Runtime::new()?;
    let report = runtime.block_on(hexdb_core::restore::restore_to_cut(config.clone(), &prefix, Some(moment), &to, &hex_config, keys.clone()))?;
    assert_eq!(report.search_until, moment);
    assert!(report.time <= moment && report.time >= included, "{:?}", report);
    assert_eq!(report.partitions.iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![0, 1], "{:?}", report);

    // Each partition, started by itself, holds the counter from before the moment.
    for (partition, account) in [(0, &low), (1, &high)] {
        let mut server = TestServer::start()?;
        server.stop()?;
        std::fs::remove_dir_all(server.data_dir())?;
        std::fs::rename(to.join(format!("partition-{}", partition)), server.data_dir())?;
        server.launch()?;
        let doc = server.get_doc("accounts", account)?;
        assert_eq!(doc.as_ref().map(|d| d["n"].clone()), Some(json!(10)), "partition {}: {:?}", partition, doc);
    }

    // Freeze shipping. A target just beyond partition 0's last proof must still find a
    // common cut. A request for that exact moment on one partition must still fail.
    a.kill();
    b.kill();
    let p0 = format!("{}/partition-0", prefix);
    let latest = runtime.block_on(hexdb_core::restore::restore(config.clone(), &p0, None, &a.dir().join("latest"), &keys))?.target.unwrap();
    let gap = latest + 2_000;
    let exact = a.dir().join("exact");
    let error = runtime.block_on(hexdb_core::restore::restore(config.clone(), &p0, Some(gap), &exact, &keys)).unwrap_err();
    assert!(error.to_string().contains("later than this history can prove"), "{:#}", error);
    assert!(!exact.exists());
    let earlier = runtime.block_on(hexdb_core::restore::restore_to_cut(config, &prefix, Some(gap), &a.dir().join("earlier"), &hex_config, keys))?;
    assert_eq!(earlier.search_until, latest);
    assert!(earlier.time >= report.time && earlier.time <= latest, "{:?}", earlier);
    assert_eq!(earlier.partitions.len(), 2);
    Ok(())
}
