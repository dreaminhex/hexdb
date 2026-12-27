//! Partitioned writes (`partitioning.enabled`): setting the
//! partition map, which a lattice accepts with several partitions only while it
//! holds no user documents, and a hex taking user writes only for the slices its
//! partition owns.

use anyhow::{bail, Result};
use hexdb_tests::{SimulatedSlack, TestOptions, TestServer, TEST_ADMIN_PASSWORD, TEST_ENCRYPTION_KEY};
use reqwest::Method;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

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

/// A hex of a two-hex lattice with partitioning on.
fn lattice_hex(ports: &[u16], i: usize, ram_mb: u64) -> TestOptions {
    TestOptions {
        lattice: Some(format!("partitions-{}", ports[0])),
        discovery_port: Some(ports[i]),
        peers: ports.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, p)| format!("127.0.0.1:{}", p)).collect(),
        ram_mb: Some(ram_mb),
        discovery_interval_seconds: Some(1),
        // Integration messages go to a simulated Slack on this machine.
        extra_toml: "\n[partitioning]\nenabled = true\n\n[integrations]\nslack_hosts = [\"127.0.0.1\"]\nprivate_networks = true\n".into(),
        ..Default::default()
    }
}

fn enabled() -> TestOptions {
    TestOptions { extra_toml: "\n[partitioning]\nenabled = true\n".into(), ..Default::default() }
}

/// Documents in `tess` on this hex's partition only (a plain count merges every partition's).
fn local_count(server: &TestServer, tess: &str) -> Result<u64> {
    let res = server.request(Method::GET, &format!("/{}/count", tess), None, &[("x-hexdb-partition-local", "1")])?;
    Ok(res.body["count"].as_u64().unwrap_or(u64::MAX))
}

/// Pause or resume automatic rebalancing (stage 4), on partition 0's Overseer.
fn rebalancing(server: &TestServer, paused: bool) -> Result<()> {
    let res = server.request(Method::POST, "/status/partitions/rebalance", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "paused": paused })), &[])?;
    if res.status != 200 {
        bail!("rebalancing: {} {}", res.status, res.body);
    }
    Ok(())
}

fn hex_id(server: &TestServer) -> Result<String> {
    Ok(server.request(Method::GET, "/status", None, &[])?.body["id"].as_str().unwrap_or_default().to_string())
}

/// Two partitions: the low 32 slices with this hex, the high 32 with no hex yet.
fn split(me: &str) -> Value {
    json!([
        { "id": 0, "slices": (0..32).collect::<Vec<u32>>(), "hexes": [me] },
        { "id": 1, "slices": (32..64).collect::<Vec<u32>>(), "hexes": [] },
    ])
}

#[test]
fn an_empty_lattice_splits_at_once_and_then_writes_only_its_own_slices() -> Result<()> {
    let server = TestServer::start_with(enabled())?;
    let me = hex_id(&server)?;
    let put = |password: &str, partitions: Value| server.request(Method::PUT, "/status/partitions", Some(&json!({ "password": password, "partitions": partitions })), &[]);

    // The password is checked again.
    assert_eq!(put("wrong password", split(&me))?.status, 403);

    // With documents, slices move rather than change owner at once, so a partition with
    // no hexes to copy them to can't be given any.
    let id = server.insert("orders", &json!({ "n": 1 }))?;
    let res = put(TEST_ADMIN_PASSWORD, split(&me))?;
    assert_eq!(res.status, 400, "{}", res.body);
    assert!(res.body.to_string().contains("has no hexes"), "{}", res.body);
    assert_eq!(server.request(Method::GET, "/status/partitions", None, &[])?.body["epoch"], 1);

    // Invalid maps are refused: a slice in no partition.
    server.delete("orders", &id)?;
    let gap = json!([{ "id": 0, "slices": (0..32).collect::<Vec<u32>>(), "hexes": [me] }]);
    assert_eq!(put(TEST_ADMIN_PASSWORD, gap)?.status, 400);

    // Empty: accepted.
    let res = put(TEST_ADMIN_PASSWORD, split(&me))?;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.body["epoch"], 2, "{}", res.body);
    assert_eq!(res.body["this_hex"], 0, "{}", res.body);
    assert_eq!(res.body["partitions"][1]["slices"].as_array().map(Vec::len), Some(32), "{}", res.body);

    // New documents get IDs in this hex's partition, so inserts land here.
    for n in 0..40 {
        let res = server.request(Method::POST, "/orders", Some(&json!({ "n": n })), &[])?;
        assert_eq!(res.status, 201, "{}", res.body);
        let id: ulid::Ulid = res.body["id"].as_str().unwrap_or_default().parse()?;
        assert!(hexdb_core::slicing::slice_of("orders", id) < 32, "a document for partition 1 was stored here");
    }
    assert_eq!(local_count(&server, "orders")?, 40);
    // A write to a document of partition 1 (no hex leads it yet) is refused untouched.
    let theirs = loop {
        let id = ulid::Ulid::generate();
        if hexdb_core::slicing::slice_of("orders", id) >= 32 {
            break id;
        }
    };
    let res = server.request(Method::PUT, &format!("/orders/{}", theirs), Some(&json!({ "n": 1 })), &[])?;
    assert_eq!(res.status, 503, "{}", res.body);
    assert_eq!(res.body["error"]["code"], "partition_unavailable", "{}", res.body);
    // A transaction naming it can't read it from partition 1, which has no Overseer: refused,
    // with nothing written. Upserts are refused as crossing partitions.
    let tx = json!({ "operations": [{ "op": "insert", "tessellation": "orders", "data": { "n": 1 } }, { "op": "replace", "tessellation": "orders", "id": theirs.to_string(), "data": { "n": 2 } }] });
    let res = server.request(Method::POST, "/transactions", Some(&tx), &[])?;
    assert_eq!(res.status, 503, "{}", res.body);
    assert_eq!(res.body["error"]["code"], "partition_unavailable", "{}", res.body);
    let res = server.request(Method::POST, "/orders/_upsert", Some(&json!({ "key": ["n"], "documents": [{ "n": 1 }] })), &[])?;
    assert_eq!(res.status, 409, "{}", res.body);
    assert_eq!(local_count(&server, "orders")?, 40);

    // System writes (users) aren't placed by hash: they always work on partition 0.
    let user = server.request(Method::POST, "/users", Some(&json!({ "login": "ada", "password": "correct horse battery", "email_address": "ada@example.com", "roles": [] })), &[])?;
    assert!(user.status.is_success(), "{}", user.body);

    // With documents, a new layout is a target the slices move to: partition 1 is drained
    // (once it has an Overseer to copy from; it has none here, so nothing moves).
    let res = put(TEST_ADMIN_PASSWORD, json!([{ "id": 0, "slices": (0..64).collect::<Vec<u32>>(), "hexes": [me] }]))?;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.body["partitions"][1]["slices"].as_array().map(Vec::len), Some(32), "{}", res.body);
    assert_eq!(res.body["rebalancing"]["draining"], json!([1]), "{}", res.body);
    assert_eq!(res.body["rebalancing"]["target"].as_object().map(|t| t.len()), Some(64), "{}", res.body);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(server.request(Method::GET, "/status/partitions", None, &[])?.body["moves"], json!([]));
    Ok(())
}

#[test]
fn the_map_stays_put_while_partitioning_is_off() -> Result<()> {
    let server = TestServer::start()?;
    let me = hex_id(&server)?;
    let res = server.request(Method::PUT, "/status/partitions", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "partitions": split(&me) })), &[])?;
    assert_eq!(res.status, 400, "{}", res.body);
    assert!(res.body.to_string().contains("partitioning.enabled"), "{}", res.body);
    Ok(())
}

/// Two partitions of one hex each: each hex leads its own group, writes land only in
/// the partition that owns them, and partition 0's users, keys and tessellation
/// definitions reach the other partition through the system stream.
#[test]
fn each_partition_leads_itself_and_partition_zero_serves_the_system_tessellations() -> Result<()> {
    let ports = [TestServer::free_port()?, TestServer::free_port()?, TestServer::free_port()?];
    let a = TestServer::start_with(lattice_hex(&ports, 0, 4096))?;
    let b = TestServer::start_with(lattice_hex(&ports, 1, 1024))?;
    let role = |s: &TestServer| -> Result<String> { Ok(s.request(Method::GET, "/status", None, &[])?.body["hex_type"].as_str().unwrap_or_default().to_string()) };
    wait_until(Duration::from_secs(30), "one Overseer and a replica", || Ok(role(&a)? == "Overseer" && role(&b)? != "Overseer"))?;
    let (ida, idb) = (hex_id(&a)?, hex_id(&b)?);

    let map = json!([
        { "id": 0, "slices": (0..32).collect::<Vec<u32>>(), "hexes": [ida] },
        { "id": 1, "slices": (32..64).collect::<Vec<u32>>(), "hexes": [idb] },
    ]);
    let res = a.request(Method::PUT, "/status/partitions", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "partitions": map })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);

    // B learns the map and leads partition 1; A keeps leading partition 0.
    wait_until(Duration::from_secs(30), "B to lead partition 1", || {
        let p = b.request(Method::GET, "/status/partitions", None, &[])?.body;
        Ok(p["epoch"] == 2 && p["this_hex"] == 1 && role(&b)? == "Overseer")
    })?;
    assert_eq!(role(&a)?, "Overseer");

    // Stage 4: a hex that joins later, labelled for a new partition, is listed as a candidate
    // on partition 0's Overseer; the map doesn't place it, so it holds nothing and isn't elected.
    let c = TestServer::start_with(TestOptions { extra_toml: "
[partitioning]
enabled = true
join_as = \"p2\"
".into(), ..lattice_hex(&ports, 2, 512) })?;
    let idc = hex_id(&c)?;
    wait_until(Duration::from_secs(30), "C listed as a candidate", || {
        let p = a.request(Method::GET, "/status/partitions", None, &[])?.body;
        Ok(p["candidates"].as_array().is_some_and(|l| l.iter().any(|h| h["id"] == idc.as_str() && h["join_as"] == "p2")))
    })?;
    assert_ne!(role(&c)?, "Overseer");
    drop(c);

    // Each hex's inserts land in its own partition's slices.
    let mut on_b = None;
    for (server, low) in [(&a, true), (&b, false)] {
        for n in 0..20 {
            let res = server.request(Method::POST, "/orders", Some(&json!({ "n": n })), &[])?;
            assert_eq!(res.status, 201, "{}", res.body);
            let id: ulid::Ulid = res.body["id"].as_str().unwrap_or_default().parse()?;
            assert_eq!(hexdb_core::slicing::slice_of("orders", id) < 32, low, "a document landed in the wrong partition");
            if !low {
                on_b = Some(id);
            }
        }
    }
    assert_eq!((local_count(&a, "orders")?, local_count(&b, "orders")?), (20, 20), "each partition holds exactly its own documents");
    // A change to partition 1's document sent to A is passed to B, which owns it.
    let id = on_b.unwrap();
    let res = a.request(Method::PATCH, &format!("/orders/{}", id), Some(&json!({ "n": 99 })), &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    assert_eq!(b.get_doc("orders", &id.to_string())?.map(|d| d["n"].clone()), Some(json!(99)));
    // Reads: one document from either hex; queries and counts from both partitions, merged.
    assert_eq!(a.get_doc("orders", &id.to_string())?.map(|d| d["n"].clone()), Some(json!(99)), "A passes the read to B");
    let local = a.request(Method::GET, "/orders/count", None, &[("x-hexdb-partition-local", "1")])?;
    assert_eq!(local.body["count"], 20, "{}", local.body);
    for server in [&a, &b] {
        assert_eq!(server.request(Method::GET, "/orders/count", None, &[])?.body["count"], 40);
        let res = server.request(Method::POST, "/orders/_query", Some(&json!({ "sort": "-n", "limit": 5, "offset": 2, "fields": ["n"] })), &[])?;
        assert_eq!(res.status, 200, "{}", res.body);
        assert_eq!(res.body["total"], 40, "{}", res.body);
        let ns: Vec<i64> = res.body["documents"].as_array().unwrap().iter().filter_map(|d| d["n"].as_i64()).collect();
        // 99 (B's 19, patched), A's 19, then 18, 18, 17, 17, ...: offset 2 skips the first two.
        assert_eq!(ns, vec![18, 18, 17, 17, 16], "{}", res.body);
        // Each partition's part, timed, with its own plan.
        let parts = res.body["plan"]["partitions"].as_array().cloned().unwrap_or_default();
        assert_eq!(parts.len(), 2, "{}", res.body["plan"]);
        assert!(parts.iter().all(|p| p["millis"].is_f64() && p["rows"] == 7 && p["plan"]["path"].is_string()), "{}", res.body["plan"]);
        let listed = server.request(Method::GET, "/orders?sort=n&limit=3", None, &[])?;
        let ns: Vec<i64> = listed.body["documents"].as_array().unwrap().iter().filter_map(|d| d["n"].as_i64()).collect();
        assert_eq!(ns, vec![0, 0, 1], "{}", listed.body);
    }
    // The change feed merges both partitions' feeds, with a cursor per partition.
    let start = a.request(Method::GET, "/changes", None, &[])?;
    assert_eq!(start.status, 200, "{}", start.body);
    let cursor = start.body["cursor"].as_str().unwrap_or_default().to_string();
    assert!(cursor.contains("0:") && cursor.contains("1:"), "{}", start.body);
    let in_a = a.request(Method::POST, "/orders", Some(&json!({ "n": 500 })), &[])?.body["id"].as_str().unwrap_or_default().to_string();
    let in_b = b.request(Method::POST, "/orders", Some(&json!({ "n": 501 })), &[])?.body["id"].as_str().unwrap_or_default().to_string();
    let feed = b.request(Method::GET, &format!("/changes?after={}&tessellation=orders&wait=5", cursor), None, &[])?;
    assert_eq!(feed.status, 200, "{}", feed.body);
    let seen: Vec<(i64, i64)> = feed.body["changes"].as_array().unwrap().iter().filter_map(|c| Some((c["document"]["n"].as_i64()?, c["partition"].as_i64()?))).collect();
    assert!(seen.contains(&(500, 0)) && seen.contains(&(501, 1)), "{}", feed.body);
    let again = a.request(Method::GET, &format!("/changes?after={}&tessellation=orders", feed.body["cursor"].as_str().unwrap_or_default()), None, &[])?;
    assert_eq!(again.body["changes"].as_array().map(Vec::len), Some(0), "nothing twice: {}", again.body);
    let res = a.request(Method::GET, "/changes/stream", None, &[])?;
    assert_eq!(res.status, 409, "{}", res.body);
    // Back to the documents: the two just added are counted everywhere.
    assert_eq!(a.request(Method::GET, "/orders/count", None, &[])?.body["count"], 42);

    // A transaction across both partitions, sent to partition 0: two-phase commit over the
    // lattice calls. Both documents change, with their versions in the results.
    let tx = json!({ "operations": [
        { "op": "patch", "tessellation": "orders", "id": in_a, "data": { "n": 600 }, "if_match": { "n": 500 } },
        { "op": "patch", "tessellation": "orders", "id": in_b, "data": { "n": 601 }, "if_match": { "n": 501 } },
    ] });
    let res = a.request(Method::POST, "/transactions", Some(&tx), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    for (i, (id, n)) in [(&in_a, 600), (&in_b, 601)].into_iter().enumerate() {
        let doc = b.request(Method::GET, &format!("/orders/{}", id), None, &[])?;
        assert_eq!(doc.body["n"], n, "{}", doc.body);
        assert!(res.body["results"][i]["version"].as_u64().is_some(), "{}", res.body);
    }
    // One whose precondition fails in partition 1 changes neither.
    let tx = json!({ "operations": [
        { "op": "patch", "tessellation": "orders", "id": in_a, "data": { "n": 700 } },
        { "op": "patch", "tessellation": "orders", "id": in_b, "data": { "n": 701 }, "if_match": { "n": 501 } },
    ] });
    assert_eq!(a.request(Method::POST, "/transactions", Some(&tx), &[])?.status, 409);
    assert_eq!(a.request(Method::GET, &format!("/orders/{}", in_a), None, &[])?.body["n"], 600);
    assert_eq!(b.request(Method::GET, &format!("/orders/{}", in_b), None, &[])?.body["n"], 601);

    // A rolled-back cross-partition write publishes no document event for either side.
    let no_delivery = a.request(Method::GET, &format!("/changes?after={}&tessellation=orders&limit=100", feed.body["cursor"].as_str().unwrap_or_default()), None, &[])?;
    assert!(no_delivery.status.is_success(), "{}", no_delivery.body);
    assert!(no_delivery.body["changes"].as_array().unwrap().iter().all(|c| c["document"]["n"] != 700 && c["document"]["n"] != 701), "rollback delivered a change: {}", no_delivery.body);

    // With an Idempotency-Key, the transaction runs in the partition the key hashes to,
    // whichever hex gets it: the same request sent to the other partition is replayed.
    let tx = json!({ "operations": [
        { "op": "patch", "tessellation": "orders", "id": in_a, "data": { "n": 610 }, "if_match": { "n": 600 } },
        { "op": "patch", "tessellation": "orders", "id": in_b, "data": { "n": 611 }, "if_match": { "n": 601 } },
    ] });
    let first = b.request(Method::POST, "/transactions", Some(&tx), &[("Idempotency-Key", "move-1")])?;
    assert_eq!(first.status, 200, "{}", first.body);
    let again = a.request(Method::POST, "/transactions", Some(&tx), &[("Idempotency-Key", "move-1")])?;
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.headers.get("idempotent-replayed").and_then(|v| v.to_str().ok()), Some("true"), "{}", again.body);
    assert_eq!(again.body, first.body);
    assert_eq!(a.request(Method::GET, &format!("/orders/{}", in_b), None, &[])?.body["n"], 611);

    // delete_where in a transaction deletes the matches in both partitions, together.
    let tx = json!({ "operations": [{ "op": "delete_where", "tessellation": "orders", "filter": { "n": { "$in": [610, 611] } } }] });
    let res = a.request(Method::POST, "/transactions", Some(&tx), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.body["results"][0]["document"]["deleted"], 2, "{}", res.body);
    assert_eq!(b.request(Method::GET, &format!("/orders/{}", in_b), None, &[])?.status, 404);
    assert_eq!(a.request(Method::GET, "/orders/count", None, &[])?.body["count"], 40);

    // A keyed insert runs in the partition its key hashes to: a retry through the other
    // partition's hex is replayed, not inserted again.
    let mut ids = Vec::new();
    for server in [&b, &a] {
        let res = server.request(Method::POST, "/orders", Some(&json!({ "n": 700 })), &[("Idempotency-Key", "insert-1")])?;
        assert_eq!(res.status, 201, "{}", res.body);
        ids.push(res.body["id"].as_str().unwrap_or_default().to_string());
    }
    assert_eq!(ids[0], ids[1], "the retry was replayed");
    let res = a.request(Method::POST, "/orders/_query", Some(&json!({ "filter": { "n": 700 } })), &[])?;
    assert_eq!(res.body["documents"].as_array().map_or(0, Vec::len), 1, "{}", res.body);

    // A unique index on a split lattice, built online over both partitions' documents:
    // then a value is unique across them. One whose values repeat across partitions (t0,
    // once in each) is refused and left nowhere.
    let mut emails = Vec::new();
    for (i, server) in [&a, &b, &a, &b].into_iter().enumerate() {
        let res = server.request(Method::POST, "/people", Some(&json!({ "email": format!("p{}@x", i), "team": if i < 2 { "t0".to_string() } else { format!("t{}", i) } })), &[])?;
        assert_eq!(res.status, 201, "{}", res.body);
        emails.push(format!("p{}@x", i));
    }
    let res = b.request_slow(Method::POST, "/tessellations/people/indexes", Some(&json!({ "name": "email", "fields": ["email"], "unique": true })), Duration::from_secs(180))?;
    assert_eq!(res.status, 201, "{}", res.body);
    for server in [&a, &b] {
        for email in &emails {
            let res = server.request(Method::POST, "/people", Some(&json!({ "email": email })), &[])?;
            assert_eq!(res.status, 409, "{} again: {}", email, res.body);
        }
    }
    let res = b.request(Method::POST, "/people", Some(&json!({ "email": "new@x" })), &[])?;
    assert_eq!(res.status, 201, "{}", res.body);
    let res = a.request(Method::POST, "/people", Some(&json!({ "email": "new@x" })), &[])?;
    assert_eq!(res.status, 409, "{}", res.body);
    // An upsert by a unique index's fields finds its documents in any partition: p1 is in
    // partition 1, upserted through partition 0. Other key fields are refused.
    let up = json!({ "key": ["email"], "documents": [{ "email": "p1@x", "team": "t0", "n": 1 }, { "email": "up@x", "n": 2 }] });
    let res = a.request(Method::POST, "/people/_upsert", Some(&up), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!((res.body["replaced"].as_u64(), res.body["inserted"].as_u64()), (Some(1), Some(1)), "{}", res.body);
    let replaced = res.body["ids"][0].as_str().unwrap_or_default().to_string();
    assert_eq!(b.request(Method::GET, &format!("/people/{}", replaced), None, &[])?.body["n"], 1);
    let res = b.request(Method::POST, "/people/_upsert", Some(&json!({ "key": ["email"], "documents": [{ "email": "up@x", "n": 3 }] })), &[])?;
    assert_eq!(res.body["replaced"], 1, "{}", res.body);
    let res = a.request(Method::POST, "/people/_upsert", Some(&json!({ "key": ["team"], "documents": [{ "team": "t9" }] })), &[])?;
    assert_eq!(res.status, 409, "{}", res.body);
    let res = a.request_slow(Method::POST, "/tessellations/people/indexes", Some(&json!({ "name": "team", "fields": ["team"], "unique": true })), Duration::from_secs(180))?;
    assert_eq!(res.status, 409, "{}", res.body);
    for server in [&a, &b] {
        let indexes = server.request(Method::GET, "/tessellations/people/indexes", None, &[])?.body;
        assert!(!indexes.to_string().contains("\"team\""), "{}", indexes);
    }

    // A delete with linked children: every partition takes part, and the children in both go.
    let ada = a.request(Method::POST, "/customers", Some(&json!({ "name": "Ada" })), &[])?.body["id"].as_str().unwrap_or_default().to_string();
    assert_eq!(a.request(Method::POST, "/messages", Some(&json!({ "customer_id": null })), &[])?.status, 201);
    let linked = json!({ "fields": { "customer_id": { "type": "string", "nullable": true, "parent": { "tessellation": "customers", "on_delete": "cascade" } } } });
    let res = a.request(Method::POST, "/tessellations/messages/schemas", Some(&linked), &[])?;
    assert_eq!(res.status, 201, "{}", res.body);
    wait_until(Duration::from_secs(30), "the link to reach partition 1", || {
        Ok(b.request(Method::GET, "/tessellations/customers", None, &[])?.body["children"].as_array().is_some_and(|c| !c.is_empty()))
    })?;
    let here = a.request(Method::POST, "/messages", Some(&json!({ "customer_id": ada })), &[])?.body["id"].as_str().unwrap_or_default().to_string();
    let there = b.request(Method::POST, "/messages", Some(&json!({ "customer_id": ada })), &[])?.body["id"].as_str().unwrap_or_default().to_string();
    let res = a.request(Method::DELETE, &format!("/customers/{}", ada), None, &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    assert_eq!(a.request(Method::GET, &format!("/messages/{}", here), None, &[])?.status, 404);
    assert_eq!(b.request(Method::GET, &format!("/messages/{}", there), None, &[])?.status, 404, "the child in partition 1 went too");

    // Its history is one batch, merged from both partitions, and restoring it puts back
    // what both deleted, together.
    let res = b.request(Method::GET, "/deletes?limit=1", None, &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    let batch = res.body["batches"][0]["batch"].as_str().unwrap_or_default().to_string();
    assert_eq!(res.body["batches"][0]["counts"]["messages"], 2, "{}", res.body);
    assert_eq!(res.body["batches"][0]["counts"]["customers"], 1, "{}", res.body);
    let res = b.request(Method::GET, &format!("/deletes/{}", batch), None, &[])?;
    assert_eq!(res.body["in_trash"].as_array().map_or(0, Vec::len), 3, "{}", res.body);
    let res = b.request(Method::POST, &format!("/deletes/{}/restore", batch), None, &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.body["restored"]["messages"], 2, "{}", res.body);
    assert_eq!(a.request(Method::GET, &format!("/customers/{}", ada), None, &[])?.status, 200);
    assert_eq!(a.request(Method::GET, &format!("/messages/{}", here), None, &[])?.status, 200);
    assert_eq!(b.request(Method::GET, &format!("/messages/{}", there), None, &[])?.status, 200);
    let res = a.request(Method::POST, &format!("/deletes/{}/restore", batch), None, &[])?;
    assert_eq!(res.status, 409, "restored once: {}", res.body);

    // An enforced link from partition 1 to a parent in partition 0: a two-phase write that
    // holds the parent there. A parent that doesn't exist is refused.
    let grace = a.request(Method::POST, "/customers", Some(&json!({ "name": "Grace" })), &[])?.body["id"].as_str().unwrap_or_default().to_string();
    assert_eq!(a.request(Method::POST, "/invoices", Some(&json!({ "customer_id": null })), &[])?.status, 201);
    let enforced = json!({ "fields": { "customer_id": { "type": "string", "nullable": true, "parent": { "tessellation": "customers", "on_delete": "restrict", "enforce": true } } } });
    let res = a.request(Method::POST, "/tessellations/invoices/schemas", Some(&enforced), &[])?;
    assert_eq!(res.status, 201, "{}", res.body);
    wait_until(Duration::from_secs(30), "the enforced link to reach partition 1", || {
        Ok(b.request(Method::GET, "/tessellations/invoices", None, &[])?.body["links"].as_array().is_some_and(|l| !l.is_empty()))
    })?;
    let res = b.request(Method::POST, "/invoices", Some(&json!({ "customer_id": grace })), &[])?;
    assert_eq!(res.status, 201, "{}", res.body);
    let invoice = res.body["id"].as_str().unwrap_or_default().to_string();
    let missing = ulid::Ulid::generate().to_string();
    let res = b.request(Method::POST, "/invoices", Some(&json!({ "customer_id": missing })), &[])?;
    assert_eq!(res.status, 422, "{}", res.body);
    // The restrict link holds across partitions too: Grace can't be deleted while it exists.
    let res = a.request(Method::DELETE, &format!("/customers/{}", grace), None, &[])?;
    assert_eq!(res.status, 409, "{}", res.body);
    assert_eq!(b.request(Method::GET, &format!("/invoices/{}", invoice), None, &[])?.status, 200);

    // Queues are partition 0's, whichever hex is asked: a message used through partition 1's
    // hex goes to its dead-letter queue in one commit there.
    for queue in [json!({ "name": "dead" }), json!({ "name": "jobs", "max_receives": 1, "dead_letter": "dead" })] {
        let res = b.request(Method::POST, "/queues", Some(&queue), &[])?;
        assert_eq!(res.status, 201, "{}", res.body);
    }
    let res = b.request(Method::POST, "/queues/jobs/messages", Some(&json!({ "messages": [{ "body": "once" }] })), &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    let got = b.request(Method::POST, "/queues/jobs/receive", Some(&json!({})), &[])?.body;
    let receipt = got["messages"][0]["receipt"].clone();
    assert!(receipt.is_string(), "{}", got);
    assert_eq!(b.request(Method::POST, "/queues/jobs/nack", Some(&json!({ "receipts": [receipt] })), &[])?.body["released"], 1);
    let again = a.request(Method::POST, "/queues/jobs/receive", Some(&json!({})), &[])?.body;
    assert!(again["messages"].as_array().is_some_and(Vec::is_empty), "received once already: {}", again);
    let dead = b.request(Method::POST, "/queues/dead/receive", Some(&json!({ "wait_seconds": 5 })), &[])?.body;
    assert_eq!(dead["messages"][0]["body"], "once", "{}", dead);

    // A lattice backup is taken at a cut, one part per partition on its Overseer. Sent to B,
    // it goes to partition 0's Overseer (A), which takes it.
    let res = b.request(Method::POST, "/backup", Some(&json!({ "name": "at-cut" })), &[])?;
    assert_eq!(res.status, 201, "{}", res.body);
    assert_eq!(res.body["cut"]["partitions"], 2, "{}", res.body);
    assert_eq!(res.body["cut"]["parts"].as_array().map(Vec::len), Some(2), "{}", res.body);
    let manifest = |s: &TestServer| -> Result<Value> { Ok(serde_json::from_slice(&std::fs::read(s.dir().join("backups/at-cut/backup.json"))?)?) };
    let (ma, mb) = (manifest(&a)?, manifest(&b)?);
    assert_eq!((ma["cut"]["partition"].clone(), mb["cut"]["partition"].clone()), (json!(0), json!(1)), "{} {}", ma, mb);
    assert_eq!(ma["cut"]["id"], mb["cut"]["id"], "one cut");
    assert_eq!(ma["cut"]["parts"], res.body["cut"]["parts"], "partition 0's part names every part");
    assert!(ma["complete"] == true && mb["complete"] == true && mb["scope"] == "partition", "{}", mb);
    // A's drill checks its own part and that B's is there; without B's part it fails.
    let drill = |name: &str| -> Result<Value> {
        let before = a.request(Method::GET, "/backups/drill", None, &[])?.body["last"]["at"].as_i64();
        let res = a.request(Method::POST, "/backups/drill", None, &[])?;
        assert!(res.status.is_success(), "{}", res.body);
        let mut last = Value::Null;
        wait_until(Duration::from_secs(60), name, || {
            last = a.request(Method::GET, "/backups/drill", None, &[])?.body["last"].clone();
            Ok(last["at"].as_i64() != before)
        })?;
        Ok(last)
    };
    let ok = drill("the drill")?;
    assert_eq!(ok["outcome"], "ok", "{}", ok);
    std::fs::remove_dir_all(b.dir().join("backups/at-cut"))?;
    let failed = drill("the drill without B's part")?;
    assert_eq!(failed["outcome"], "failed", "{}", failed);
    assert!(failed["reason"].as_str().unwrap_or_default().contains("partition 1"), "{}", failed);
    // `hexdb restore-map` on partition 0's part lists only the hexes that took the parts.
    let hex_config = hexdb_core::config::load_config_from(Some(&a.dir().join("hexdb.toml")))?;
    let keys = std::sync::Arc::new(hexdb_core::crypt::KeyRing::new(&hexdb_core::crypt::decode_encryption_key(TEST_ENCRYPTION_KEY)?, &[]));
    let hexes = tokio::runtime::Runtime::new()?.block_on(hexdb_core::restore::restore_map(&a.dir().join("backups/at-cut"), &hex_config, keys))?;
    assert_eq!(hexes, vec![(0, hex_id(&a)?), (1, hex_id(&b)?)]);

    // What can't be merged yet is refused, not answered from one partition.
    for (path, body) in [("/orders/_aggregate", json!({ "group_by": [], "aggregates": [{ "op": "count" }] })), ("/sql", json!({ "query": "SELECT COUNT(*) FROM orders" }))] {
        let res = a.request(Method::POST, path, Some(&body), &[])?;
        assert_eq!(res.status, 409, "{} {}", path, res.body);
        assert_eq!(res.body["error"]["code"], "cross_partition", "{}", res.body);
    }

    // A user made on partition 0 reaches partition 1 through the system stream.
    let res = a.request(Method::POST, "/users", Some(&json!({ "login": "ada", "password": "correct horse battery", "email_address": "ada@example.com", "roles": [] })), &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    wait_until(Duration::from_secs(30), "the user to reach partition 1", || {
        Ok(b.request(Method::GET, "/users", None, &[])?.body.to_string().contains("\"ada\""))
    })?;
    // A user made through partition 1 is passed to partition 0, which keeps users.
    let res = b.request(Method::POST, "/users", Some(&json!({ "login": "bob", "password": "correct horse battery", "email_address": "bob@example.com", "roles": [] })), &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    assert!(a.request(Method::GET, "/users", None, &[])?.body.to_string().contains("\"bob\""));
    wait_until(Duration::from_secs(30), "bob to reach partition 1", || Ok(b.request(Method::GET, "/users", None, &[])?.body.to_string().contains("\"bob\"")))?;

    // An index defined on partition 0 reaches partition 1 with the catalog.
    let res = a.request(Method::POST, "/tessellations/orders/indexes", Some(&json!({ "name": "by_n", "fields": ["n"] })), &[])?;
    assert!(res.status.is_success(), "{}", res.body);
    wait_until(Duration::from_secs(30), "the index to reach partition 1", || {
        Ok(b.request(Method::GET, "/tessellations/orders/indexes", None, &[])?.body.to_string().contains("by_n"))
    })?;

    // Integration delivery: with no rule nothing is captured; a rule saved on partition 0
    // reaches partition 1 through the system stream, and each partition captures and keeps
    // its own events, exactly once each, posting one message per event.
    let slack = SimulatedSlack::start()?;
    for (server, partition) in [(&a, 0), (&b, 1)] {
        let delivery = server.request(Method::GET, &format!("/integrations/delivery/{partition}"), None, &[])?;
        assert_eq!(delivery.status, 200, "{}", delivery.body);
        assert_eq!((delivery.body["status"]["outbox"].as_u64(), delivery.body["status"]["active"].as_u64()), (Some(0), Some(0)), "{}", delivery.body);
    }
    a.user_with_roles("notifier", json!([{ "name": "reader", "tessellations": ["orders"] }]))?;
    let notifier_ref = a.principal_ref("notifier")?;
    let connection = json!({
        "id": "slack", "name": "Slack", "provider": "slack", "account_id": "workspace",
        "owner": notifier_ref, "principal_user_id": notifier_ref, "credential": slack.webhook("partitions"),
        "allowed_destinations": ["sales"], "enabled": true
    });
    let res = a.request(Method::POST, "/integrations/connections", Some(&connection), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    let rule = json!({
        "id": "leads", "name": "Leads", "connection_id": "slack", "event": "document.created",
        "tessellations": ["orders"], "filter": { "lead": true }, "fields": ["n"], "destination": "sales", "enabled": true
    });
    let res = a.request(Method::POST, "/integrations/rules", Some(&rule), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    wait_until(Duration::from_secs(30), "partition 1 to capture for the rule", || {
        Ok(b.request(Method::GET, "/integrations/delivery/1", None, &[])?.body["status"]["capturing"][0]["tessellation"] == "orders")
    })?;
    for (server, n) in [(&a, 100), (&b, 200)] {
        for lead in [true, false] {
            let res = server.request(Method::POST, "/orders", Some(&json!({ "n": n, "lead": lead })), &[])?;
            assert_eq!(res.status, 201, "{}", res.body);
        }
    }
    wait_until(Duration::from_secs(30), "a message from each partition", || Ok(slack.count() == 2))?;
    let mut events = Vec::new();
    for partition in [0u32, 1] {
        // Asked of either hex: a partition's deliveries are answered by that partition.
        for server in [&a, &b] {
            let mut deliveries = Vec::new();
            wait_until(Duration::from_secs(30), "the partition's delivery", || {
                let body = server.request(Method::GET, &format!("/integrations/delivery/{partition}?finished=true"), None, &[])?.body;
                deliveries = body["deliveries"].as_array().cloned().unwrap_or_default();
                Ok(body["status"]["outbox"] == 0 && body["status"]["active"] == 0 && !deliveries.is_empty())
            })?;
            assert_eq!(deliveries.len(), 1, "{:?}", deliveries);
            assert_eq!((deliveries[0]["partition"].as_u64(), deliveries[0]["state"].as_str()), (Some(u64::from(partition)), Some("delivered")), "{:?}", deliveries);
            events.push(deliveries[0]["event_id"].as_str().unwrap_or_default().to_string());
        }
    }
    let mut posted: Vec<String> = slack.messages();
    posted.sort();
    assert!(posted[0].contains("*n*: 100") && posted[1].contains("*n*: 200"), "{posted:?}");
    assert_eq!(events[0], events[1]);
    assert_eq!(events[2], events[3]);
    assert_ne!(events[0], events[2], "one event per partition's write");
    assert_eq!(a.request(Method::DELETE, "/integrations/rules/leads", None, &[])?.status, 204);

    // Partition 1 keeps its own documents and the system tessellations through a restart.
    let mut b = b;
    let before = local_count(&b, "orders")?;
    b.restart()?;
    wait_until(Duration::from_secs(30), "B to lead partition 1 again", || Ok(role(&b)? == "Overseer"))?;
    assert_eq!(local_count(&b, "orders")?, before);
    assert!(b.request(Method::GET, "/users", None, &[])?.body.to_string().contains("\"ada\""));
    Ok(())
}

/// Stage 4: a one-partition lattice that holds documents grows by a partition. A hex started
/// with `partitioning.join_as` waits (no data, never elected) until an administrator forms
/// a partition of it; the new partition owns no slices, so nothing moves and every document
/// stays where it was.
#[test]
fn a_waiting_hex_forms_a_partition_of_a_lattice_with_documents() -> Result<()> {
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let a = TestServer::start_with(lattice_hex(&ports, 0, 4096))?;
    for n in 0..10 {
        assert_eq!(a.request(Method::POST, "/orders", Some(&json!({ "n": n })), &[])?.status, 201);
    }
    let c = TestServer::start_with(TestOptions { extra_toml: "\n[partitioning]\nenabled = true\njoin_as = \"p1\"\n".into(), ..lattice_hex(&ports, 1, 8192) })?;
    let (ida, idc) = (hex_id(&a)?, hex_id(&c)?);
    wait_until(Duration::from_secs(30), "C listed as a candidate", || {
        let p = a.request(Method::GET, "/status/partitions", None, &[])?.body;
        Ok(p["candidates"].as_array().is_some_and(|l| l.iter().any(|h| h["id"] == idc.as_str())))
    })?;
    // Waiting, C copies nothing and isn't elected, though it has more memory than A.
    std::thread::sleep(Duration::from_secs(3));
    assert_ne!(c.request(Method::GET, "/status", None, &[])?.body["hex_type"], "Overseer");
    assert_eq!(a.request(Method::GET, "/status", None, &[])?.body["hex_type"], "Overseer");

    rebalancing(&a, true)?;
    let form = |hexes: Value, password: &str| a.request(Method::POST, "/status/partitions/form", Some(&json!({ "hexes": hexes, "password": password })), &[]);
    assert_eq!(form(json!([idc]), "wrong password")?.status, 403);
    assert_eq!(form(json!([ida]), TEST_ADMIN_PASSWORD)?.status, 400, "A is placed: not a candidate");
    let res = form(json!([idc]), TEST_ADMIN_PASSWORD)?;
    assert_eq!(res.status, 200, "{}", res.body);
    let parts = res.body["partitions"].as_array().cloned().unwrap_or_default();
    assert_eq!(parts.len(), 2, "{}", res.body);
    assert_eq!(parts[0]["hexes"], json!([ida]));
    assert_eq!(parts[0]["slices"].as_array().map(Vec::len), Some(64));
    assert_eq!((parts[1]["id"].clone(), parts[1]["hexes"].clone(), parts[1]["slices"].clone()), (json!(1), json!([idc]), json!([])));

    // C leads its own (empty) partition; the documents are all still A's, counted once.
    wait_until(Duration::from_secs(30), "C leads partition 1", || Ok(c.request(Method::GET, "/status", None, &[])?.body["hex_type"] == "Overseer"))?;
    wait_until(Duration::from_secs(30), "every document counted once", || Ok(a.request(Method::GET, "/orders/count", None, &[])?.body["count"] == 10))?;
    assert_eq!(local_count(&c, "orders")?, 0);
    // Inserts still land in A's slices, from either hex.
    for server in [&a, &c] {
        let res = server.request(Method::POST, "/orders", Some(&json!({ "n": 100 })), &[])?;
        assert_eq!(res.status, 201, "{}", res.body);
    }
    assert_eq!(local_count(&a, "orders")?, 12);
    Ok(())
}

/// Stage 4: a slice with documents moves to a new partition while a client keeps writing to
/// one of them. Every acknowledged write survives, the slice's documents are read from its
/// new partition, and the old one keeps the rest.
#[test]
fn a_slice_moves_to_a_new_partition_while_it_takes_writes() -> Result<()> {
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let a = TestServer::start_with(lattice_hex(&ports, 0, 4096))?;
    let mut ids = Vec::new();
    for n in 0..60 {
        let res = a.request(Method::POST, "/orders", Some(&json!({ "n": n })), &[])?;
        assert_eq!(res.status, 201, "{}", res.body);
        ids.push(res.body["id"].as_str().unwrap_or_default().to_string());
    }
    let slice_of = |id: &str| hexdb_core::slicing::slice_of("orders", ulid::Ulid::from_string(id).unwrap());
    let slice = slice_of(&ids[0]);
    let moving: Vec<&String> = ids.iter().filter(|id| slice_of(id) == slice).collect();
    let mut c = TestServer::start_with(TestOptions { extra_toml: "\n[partitioning]\nenabled = true\njoin_as = \"p1\"\n".into(), ..lattice_hex(&ports, 1, 1024) })?;
    let idc = hex_id(&c)?;
    wait_until(Duration::from_secs(30), "C listed as a candidate", || {
        Ok(a.request(Method::GET, "/status/partitions", None, &[])?.body["candidates"].as_array().is_some_and(|l| l.iter().any(|h| h["id"] == idc.as_str())))
    })?;
    rebalancing(&a, true)?;
    let res = a.request(Method::POST, "/status/partitions/form", Some(&json!({ "hexes": [idc], "password": TEST_ADMIN_PASSWORD })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    wait_until(Duration::from_secs(30), "C leads partition 1", || Ok(c.request(Method::GET, "/status", None, &[])?.body["hex_type"] == "Overseer"))?;

    let start = |slice: u32, to: u32| a.request(Method::POST, "/status/partitions/move", Some(&json!({ "slice": slice, "to": to, "password": TEST_ADMIN_PASSWORD })), &[]);
    assert_eq!(start(slice, 0)?.status, 400, "already partition 0's");
    assert_eq!(start(64, 1)?.status, 400, "no such slice");
    let target = moving[0].clone();
    // A keyed write before the move; its record moves with the document's slice.
    let keyed = || a.request(Method::PATCH, &format!("/orders/{}", target), Some(&json!({ "n": 1 })), &[("idempotency-key", "before-the-move")]);
    assert_eq!(keyed()?.status, 200);
    let state = |server: &TestServer| -> Result<String> { Ok(server.request(Method::GET, "/status/partitions", None, &[])?.body["moves"][0]["state"].as_str().unwrap_or_default().to_string()) };
    // Keep the destination offline until the conflict check. A fast move can
    // otherwise finish during the second admin request's password check.
    c.stop()?;
    let (last_written, refused) = std::thread::scope(|scope| -> Result<(i64, Vec<String>)> {
        // A client patching one document of the slice the whole time (through A). The fence
        // holds its writes; none is refused.
        let writer = scope.spawn(|| {
            let mut last = -1i64;
            let mut refused = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(90);
            for n in 1000.. {
                if Instant::now() > deadline || state(&a).is_ok_and(|s| s == "done") {
                    break;
                }
                if let Ok(res) = a.request(Method::PATCH, &format!("/orders/{}", target), Some(&json!({ "n": n })), &[]) {
                    if res.status == 200 {
                        last = n;
                    } else {
                        refused.push(format!("{} {}", res.status, res.body));
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            (last, refused)
        });
        std::thread::sleep(Duration::from_millis(300));
        let res = start(slice, 1)?;
        assert_eq!(res.status, 202, "{}", res.body);
        assert_eq!(start(slice ^ 1, 1)?.status, 409, "one move at a time");
        c.launch()?;
        if let Err(e) = wait_until(Duration::from_secs(90), "the move done", || Ok(state(&a)? == "done")) {
            eprintln!("MOVES {}", a.request(Method::GET, "/status/partitions", None, &[])?.body);
            for (name, server) in [("A", &a), ("C", &c)] {
                let log = std::fs::read_to_string(server.log_path()).unwrap_or_default();
                for line in log.lines().filter(|l| l.contains("lice") || l.contains("move") || l.contains("⚠️") || l.contains("fence")).collect::<Vec<_>>().iter().rev().take(25).rev() {
                    eprintln!("{} {}", name, line);
                }
            }
            return Err(e);
        }
        Ok(writer.join().unwrap())
    })?;
    assert!(last_written >= 1000, "the writer got writes through");
    assert!(refused.is_empty(), "writes held through the fence: {:?}", refused);

    let p = a.request(Method::GET, "/status/partitions", None, &[])?.body;
    assert_eq!(p["partitions"][1]["slices"], json!([slice]), "{}", p);
    assert_eq!(p["partitions"][0]["slices"].as_array().map(Vec::len), Some(63));
    // Every document is still there once, now split between the partitions.
    wait_until(Duration::from_secs(10), "counts settle", || Ok(a.request(Method::GET, "/orders/count", None, &[])?.body["count"] == 60))?;
    assert_eq!(local_count(&c, "orders")?, moving.len() as u64);
    assert_eq!(local_count(&a, "orders")?, (60 - moving.len()) as u64);
    // The last acknowledged write is the document's value, read through either hex.
    for server in [&a, &c] {
        let doc = server.request(Method::GET, &format!("/orders/{}", target), None, &[])?;
        assert_eq!(doc.body["n"], json!(last_written), "{}", doc.body);
    }
    // Its retry now runs in partition 1, which has the record: replayed, nothing written.
    let again = keyed()?;
    assert_eq!(again.headers.get("idempotent-replayed").and_then(|v| v.to_str().ok()), Some("true"), "{}", again.body);
    assert_eq!(again.body["n"], 1, "{}", again.body);
    assert_eq!(a.request(Method::GET, &format!("/orders/{}", target), None, &[])?.body["n"], json!(last_written));
    // Versions after a move carry the move generation: "1.seq". The version from before
    // the move no longer matches; the new one does.
    let etag = |server: &TestServer, id: &str| -> Result<String> {
        let res = server.request(Method::GET, &format!("/orders/{}", id), None, &[])?;
        Ok(res.headers.get("etag").and_then(|v| v.to_str().ok()).unwrap_or_default().trim_matches('"').to_string())
    };
    let last = moving[moving.len() - 1].as_str();
    let now = etag(&a, last)?;
    assert!(now.starts_with("1."), "{}", now);
    let seq: u64 = now[2..].parse()?;
    let patch = |version: Value| a.request(Method::POST, "/transactions", Some(&json!({ "operations": [{ "op": "patch", "tessellation": "orders", "id": last, "data": { "n": 6 }, "if_version": version }] })), &[]);
    assert_eq!(patch(json!(seq))?.status, 409, "a pre-move version never matches");
    let res = patch(json!(now))?;
    assert_eq!(res.status, 200, "{}", res.body);
    let after = res.body["results"][0]["version"].as_str().unwrap_or_default();
    assert!(after.starts_with("1.") && after != now, "{}", res.body);
    // Writes to the slice go to partition 1 now.
    let res = a.request(Method::PATCH, &format!("/orders/{}", last), Some(&json!({ "n": 7 })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(c.request(Method::GET, &format!("/orders/{}", last), None, &[("x-hexdb-partition-local", "1")])?.body["n"], 7);
    // Asked for its own partition only, A doesn't pass the read on: the document isn't there.
    assert_eq!(a.request(Method::GET, &format!("/orders/{}", last), None, &[("x-hexdb-partition-local", "1")])?.status, 404);
    Ok(())
}

/// Stage 4: a move stopped before its flip leaves the slice where it was, with B's copy
/// gone; a move whose destination Overseer stops mid-way copies again once it's back.
#[test]
fn a_slice_move_can_be_undone_and_survives_its_destination_restarting() -> Result<()> {
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let a = TestServer::start_with(lattice_hex(&ports, 0, 4096))?;
    let mut ids = Vec::new();
    for n in 0..60 {
        ids.push(a.request(Method::POST, "/orders", Some(&json!({ "n": n })), &[])?.body["id"].as_str().unwrap_or_default().to_string());
    }
    let slice_of = |id: &str| hexdb_core::slicing::slice_of("orders", ulid::Ulid::from_string(id).unwrap());
    let slice = slice_of(&ids[0]);
    let moving = ids.iter().filter(|id| slice_of(id) == slice).count() as u64;
    let mut c = TestServer::start_with(TestOptions { extra_toml: "\n[partitioning]\nenabled = true\njoin_as = \"p1\"\n".into(), ..lattice_hex(&ports, 1, 1024) })?;
    let idc = hex_id(&c)?;
    wait_until(Duration::from_secs(30), "C listed as a candidate", || {
        Ok(a.request(Method::GET, "/status/partitions", None, &[])?.body["candidates"].as_array().is_some_and(|l| l.iter().any(|h| h["id"] == idc.as_str())))
    })?;
    rebalancing(&a, true)?;
    assert_eq!(a.request(Method::POST, "/status/partitions/form", Some(&json!({ "hexes": [idc], "password": TEST_ADMIN_PASSWORD })), &[])?.status, 200);
    wait_until(Duration::from_secs(30), "C leads partition 1", || Ok(c.request(Method::GET, "/status", None, &[])?.body["hex_type"] == "Overseer"))?;
    let start = || a.request(Method::POST, "/status/partitions/move", Some(&json!({ "slice": slice, "to": 1, "password": TEST_ADMIN_PASSWORD })), &[]);
    let state = || -> Result<String> { Ok(a.request(Method::GET, "/status/partitions", None, &[])?.body["moves"][0]["state"].as_str().unwrap_or_default().to_string()) };

    // Guarantee the copy cannot finish before the abort request arrives.
    // Bring the destination back for cleanup and verify the rollback below.
    c.stop()?;
    assert_eq!(start()?.status, 202);
    let res = a.request(Method::POST, "/status/partitions/move/abort", Some(&json!({ "password": TEST_ADMIN_PASSWORD })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    c.launch()?;
    wait_until(Duration::from_secs(60), "the move undone", || Ok(state()? == "aborted"))?;
    let p = a.request(Method::GET, "/status/partitions", None, &[])?.body;
    assert_eq!(p["partitions"][1]["slices"], json!([]), "{}", p);
    assert_eq!(local_count(&c, "orders")?, 0);
    let res = a.request(Method::PATCH, &format!("/orders/{}", ids[0]), Some(&json!({ "n": 500 })), &[])?;
    assert_eq!(res.status, 200, "the slice takes writes again: {}", res.body);

    // The destination stops mid-way and comes back: the copy starts again and the move ends.
    assert_eq!(start()?.status, 202);
    c.kill();
    std::thread::sleep(Duration::from_secs(3));
    c.restart()?;
    wait_until(Duration::from_secs(120), "the move done", || Ok(state()? == "done"))?;
    assert_eq!(local_count(&c, "orders")?, moving);
    assert_eq!(a.request(Method::GET, "/orders/count", None, &[])?.body["count"], 60);
    assert_eq!(a.request(Method::GET, &format!("/orders/{}", ids[0]), None, &[])?.body["n"], 500);
    Ok(())
}

/// Stage 4: once a partition forms, rebalancing spreads the slices evenly by itself, can be
/// paused, undoes a move by moving its slice back, and removes a partition by moving its
/// slices out. The documents stay readable and counted once throughout.
#[test]
fn rebalancing_spreads_the_slices_and_removes_a_partition() -> Result<()> {
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let a = TestServer::start_with(lattice_hex(&ports, 0, 4096))?;
    for n in 0..100 {
        assert_eq!(a.request(Method::POST, "/orders", Some(&json!({ "n": n })), &[])?.status, 201);
    }
    let c = TestServer::start_with(TestOptions { extra_toml: "
[partitioning]
enabled = true
join_as = \"p1\"
".into(), ..lattice_hex(&ports, 1, 1024) })?;
    let idc = hex_id(&c)?;
    wait_until(Duration::from_secs(30), "C listed as a candidate", || {
        Ok(a.request(Method::GET, "/status/partitions", None, &[])?.body["candidates"].as_array().is_some_and(|l| l.iter().any(|h| h["id"] == idc.as_str())))
    })?;
    assert_eq!(a.request(Method::POST, "/status/partitions/form", Some(&json!({ "hexes": [idc], "password": TEST_ADMIN_PASSWORD })), &[])?.status, 200);
    let slices = |p: usize| -> Result<usize> { Ok(a.request(Method::GET, "/status/partitions", None, &[])?.body["partitions"][p]["slices"].as_array().map_or(0, Vec::len)) };
    wait_until(Duration::from_secs(240), "an even spread", || Ok(slices(1)? == 32))?;
    let p = a.request(Method::GET, "/status/partitions", None, &[])?.body;
    assert_eq!(p["partitions"][0]["slices"].as_array().map(Vec::len), Some(32), "{}", p);
    assert_eq!(a.request(Method::GET, "/orders/count", None, &[])?.body["count"], 100);
    assert_eq!(local_count(&a, "orders")? + local_count(&c, "orders")?, 100);

    // Undo the last move: rebalancing pauses, and the slice goes back.
    let done = p["moves"].as_array().and_then(|l| l.iter().find(|m| m["state"] == "done")).cloned().unwrap_or_default();
    let res = a.request(Method::POST, "/status/partitions/move/undo", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "id": done["id"] })), &[])?;
    assert_eq!(res.status, 202, "{}", res.body);
    wait_until(Duration::from_secs(60), "the slice back", || Ok(slices(1)? == 31))?;
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(slices(1)?, 31, "paused: nothing moves again");
    assert_eq!(a.request(Method::GET, "/status/partitions", None, &[])?.body["rebalancing"]["paused"], true);

    // A layout set by an administrator: the slices move to it (one here), then rebalancing
    // stays paused so it holds.
    let p = a.request(Method::GET, "/status/partitions", None, &[])?.body;
    let mut zero: Vec<u32> = serde_json::from_value(p["partitions"][0]["slices"].clone())?;
    let mut one: Vec<u32> = serde_json::from_value(p["partitions"][1]["slices"].clone())?;
    let given = zero.pop().unwrap_or_default();
    one.push(given);
    let ida = hex_id(&a)?;
    let layout = json!([{ "id": 0, "slices": zero, "hexes": [ida] }, { "id": 1, "slices": one, "hexes": [idc] }]);
    let res = a.request(Method::PUT, "/status/partitions", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "partitions": layout })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    wait_until(Duration::from_secs(60), "the layout in place", || {
        let p = a.request(Method::GET, "/status/partitions", None, &[])?.body;
        Ok(p["partitions"][1]["slices"].as_array().is_some_and(|l| l.contains(&json!(given))) && p["rebalancing"]["target"].is_null())
    })?;
    assert_eq!(slices(1)?, 32);
    assert_eq!(a.request(Method::GET, "/status/partitions", None, &[])?.body["rebalancing"]["paused"], true);
    assert_eq!(a.request(Method::GET, "/orders/count", None, &[])?.body["count"], 100);

    // Removing partition 1 moves its slices back and takes it off the map; C waits again.
    let res = a.request(Method::POST, "/status/partitions/remove", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "partition": 1 })), &[])?;
    assert_eq!(res.status, 202, "{}", res.body);
    if let Err(e) = wait_until(Duration::from_secs(240), "partition 1 removed", || Ok(a.request(Method::GET, "/status/partitions", None, &[])?.body["partitions"].as_array().map(Vec::len) == Some(1))) {
        let p = a.request(Method::GET, "/status/partitions", None, &[])?.body;
        eprintln!("PARTITIONS {} REBALANCING {} MOVES {}", p["partitions"], p["rebalancing"], json!(p["moves"].as_array().map(|l| l.iter().take(3).cloned().collect::<Vec<_>>())));
        return Err(e);
    }
    wait_until(Duration::from_secs(30), "every document in partition 0", || Ok(local_count(&a, "orders")? == 100))?;
    assert_eq!(a.request(Method::GET, "/orders/count", None, &[])?.body["count"], 100);
    wait_until(Duration::from_secs(30), "C a candidate again", || {
        Ok(a.request(Method::GET, "/status/partitions", None, &[])?.body["candidates"].as_array().is_some_and(|l| l.iter().any(|h| h["id"] == idc.as_str())))
    })?;
    Ok(())
}

/// File approvals on a split lattice: a submission is in its file's partition, the list
/// merges every partition's, and a decision or a content download sent to either hex
/// runs where the submission is.
#[test]
fn file_approvals_route_to_the_submissions_partition() -> Result<()> {
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let a = TestServer::start_with(lattice_hex(&ports, 0, 2048))?;
    let b = TestServer::start_with(lattice_hex(&ports, 1, 1024))?;
    let role = |s: &TestServer| -> Result<String> { Ok(s.request(Method::GET, "/status", None, &[])?.body["hex_type"].as_str().unwrap_or_default().to_string()) };
    wait_until(Duration::from_secs(30), "one Overseer and a replica", || Ok(role(&a)? == "Overseer" && role(&b)? != "Overseer"))?;
    let (ida, idb) = (hex_id(&a)?, hex_id(&b)?);
    let map = json!([
        { "id": 0, "slices": (0..32).collect::<Vec<u32>>(), "hexes": [ida] },
        { "id": 1, "slices": (32..64).collect::<Vec<u32>>(), "hexes": [idb] },
    ]);
    let res = a.request(Method::PUT, "/status/partitions", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "partitions": map })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    wait_until(Duration::from_secs(30), "B to lead partition 1", || Ok(b.request(Method::GET, "/status/partitions", None, &[])?.body["this_hex"] == 1 && role(&b)? == "Overseer"))?;

    assert_eq!(a.request(Method::POST, "/tessellations", Some(&json!({ "name": "media", "kind": "files" })), &[])?.status, 201);
    let rex = a.user_with_roles("rex", json!([{ "name": "reader", "tessellations": ["*"] }]))?;
    let rules = json!({ "default": { "reviewers": ["rex@example.com"], "required": 1 }, "tessellations": { "media": { "enabled": true } } });
    assert_eq!(b.request(Method::PUT, "/approvals/rules", Some(&rules), &[])?.status, 200, "the rules are partition 0's, from either hex");
    // B uploads only once it has partition 0's rules.
    wait_until(Duration::from_secs(30), "B to have the rules and the tessellation", || {
        Ok(b.request(Method::GET, "/approvals/rules", None, &[("x-hexdb-partition-local", "1")])?.body["rules"]["tessellations"]["media"]["enabled"] == true
            && b.request(Method::GET, "/tessellations/media", None, &[("x-hexdb-partition-local", "1")])?.status == 200)
    })?;

    // One upload on each hex: each submission is in its uploading hex's partition.
    let mut ids = Vec::new();
    for (server, low, name) in [(&a, true, "a.txt"), (&b, false, "b.txt")] {
        let res = server.send_bytes(Method::PUT, &format!("/media/_files/{}", name), name.as_bytes().to_vec(), &[])?;
        assert_eq!(res.status, 202, "{}", res.body);
        let id: ulid::Ulid = res.body["id"].as_str().unwrap_or_default().parse()?;
        assert_eq!(hexdb_core::slicing::slice_of("_approvals", id) < 32, low, "{} in the wrong partition", name);
        ids.push(id.to_string());
    }
    for server in [&a, &b] {
        let list = server.request_as(Some(&rex), Method::GET, "/approvals?waiting=true", None, &[])?;
        assert_eq!(list.body["submissions"].as_array().map(Vec::len), Some(2), "merged from both partitions: {}", list.body);
    }

    // Partition 1's submission, read, downloaded and approved through A.
    let id = &ids[1];
    assert_eq!(a.request_as(Some(&rex), Method::GET, &format!("/approvals/{}", id), None, &[])?.body["name"], "b.txt");
    assert_eq!(a.get_bytes_as(Some(&rex), &format!("/approvals/{}/content", id), &[])?.2, b"b.txt".to_vec());
    let res = a.request_as(Some(&rex), Method::POST, &format!("/approvals/{}/approve", id), None, &[])?;
    assert_eq!(res.body["status"], "approved", "{}", res.body);
    let file_id: ulid::Ulid = res.body["file_id"].as_str().unwrap_or_default().parse()?;
    assert!(hexdb_core::slicing::slice_of("media", file_id) >= 32, "the file is in its submission's partition");
    assert_eq!(b.get_bytes("/media/_files/b.txt", &[])?.2, b"b.txt".to_vec());
    Ok(())
}

/// Force the gap between two group polls: B has a cursor, but no long poll
/// outstanding when A publishes the map. A must refuse B's old group feed.
#[test]
fn a_replica_offline_during_the_split_learns_its_partition() -> Result<()> {
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let a = TestServer::start_with(lattice_hex(&ports, 0, 4096))?;
    let mut b = TestServer::start_with(lattice_hex(&ports, 1, 1024))?;
    wait_until(Duration::from_secs(30), "B following A before the split", || {
        Ok(a.request(Method::GET, "/status", None, &[])?.body["hex_type"] == "Overseer"
            && b.request(Method::GET, "/status", None, &[])?.body["replication"]["state"] == "streaming")
    })?;
    let mut map = split(&hex_id(&a)?);
    map[1]["hexes"] = json!([hex_id(&b)?]);
    b.stop()?;
    let res = a.request(Method::PUT, "/status/partitions", Some(&json!({
        "password": TEST_ADMIN_PASSWORD, "partitions": map
    })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    b.launch()?;
    wait_until(Duration::from_secs(30), "returning B leading partition 1", || {
        let p = b.request(Method::GET, "/status/partitions", None, &[])?.body;
        Ok(p["epoch"] == 2 && p["this_hex"] == 1
            && b.request(Method::GET, "/status", None, &[])?.body["hex_type"] == "Overseer")
    })?;
    assert_eq!(a.request(Method::GET, "/status/partitions", None, &[])?.body["this_hex"], 0);
    Ok(())
}

/// On a split lattice each partition reports its own plan and index counts: none of them
/// counts rows or fields the caller can't see, and an unrestricted caller still gets them all.
#[test]
fn plans_and_index_counts_dont_reveal_hidden_rows_across_partitions() -> Result<()> {
    let ports = [TestServer::free_port()?, TestServer::free_port()?];
    let a = TestServer::start_with(lattice_hex(&ports, 0, 4096))?;
    let b = TestServer::start_with(lattice_hex(&ports, 1, 1024))?;
    let role = |s: &TestServer| -> Result<String> { Ok(s.request(Method::GET, "/status", None, &[])?.body["hex_type"].as_str().unwrap_or_default().to_string()) };
    wait_until(Duration::from_secs(30), "one Overseer and a replica", || Ok(role(&a)? == "Overseer" && role(&b)? != "Overseer"))?;
    let map = json!([
        { "id": 0, "slices": (0..32).collect::<Vec<u32>>(), "hexes": [hex_id(&a)?] },
        { "id": 1, "slices": (32..64).collect::<Vec<u32>>(), "hexes": [hex_id(&b)?] },
    ]);
    let res = a.request(Method::PUT, "/status/partitions", Some(&json!({ "password": TEST_ADMIN_PASSWORD, "partitions": map })), &[])?;
    assert_eq!(res.status, 200, "{}", res.body);
    wait_until(Duration::from_secs(30), "B to lead partition 1", || {
        let p = b.request(Method::GET, "/status/partitions", None, &[])?.body;
        Ok(p["epoch"] == 2 && p["this_hex"] == 1 && role(&b)? == "Overseer")
    })?;

    // Each partition holds a row the regional role sees and one it doesn't.
    for (server, name) in [(&a, "a"), (&b, "b")] {
        for region in ["EU", "US"] {
            let doc = json!({ "region": region, "email": format!("{}-{}@x.example", region.to_lowercase(), name), "phone": "555" });
            let res = server.request(Method::POST, "/customers", Some(&doc), &[])?;
            assert_eq!(res.status, 201, "{}", res.body);
        }
    }
    let res = a.request(Method::POST, "/tessellations/customers/indexes", Some(&json!({ "fields": ["email"] })), &[])?;
    assert_eq!(res.status, 201, "{}", res.body);
    let local = [("x-hexdb-partition-local", "1")];
    let mut callers = Vec::new();
    for (name, restrictions) in [
        ("regional", json!({ "customers": { "filter": { "region": "EU" } } })),
        ("no_phone", json!({ "customers": { "hide": ["phone"] } })),
        ("everything", json!({})),
    ] {
        let res = a.request(Method::POST, "/roles", Some(&json!({ "name": name, "permissions": ["read"], "restrictions": restrictions })), &[])?;
        assert!(res.status.is_success(), "{}", res.body);
        callers.push((name, a.user_with_roles(name, json!([{ "name": name, "tessellations": ["customers"] }]))?));
    }
    for (_, key) in &callers {
        wait_until(Duration::from_secs(30), "the index and the caller on partition 1", || {
            let res = b.request_as(Some(key), Method::GET, "/tessellations/customers/indexes", None, &local)?;
            Ok(res.body["indexes"][0]["ready"] == true)
        })?;
    }

    for (name, key) in &callers {
        let withheld = *name != "everything";
        for server in [&a, &b] {
            let plans = |body: Value| -> Result<Vec<Value>> {
                let res = server.request_as(Some(key), Method::POST, "/customers/_query", Some(&body), &[])?;
                assert_eq!(res.status, 200, "{}", res.body);
                let parts = res.body["plan"]["partitions"].as_array().cloned().unwrap_or_default();
                assert_eq!(parts.len(), 2, "{}", res.body);
                Ok(parts.into_iter().map(|mut p| p["plan"].take()).collect())
            };
            // A hidden row's value looks like one nobody has; everyone else sees it counted.
            let hidden = |email: &str| -> Result<Vec<Value>> { Ok(plans(json!({ "filter": { "email": { "$startsWith": email } } }))?.into_iter().map(|p| p["index_entries"].clone()).collect()) };
            let (real, fake) = (hidden("us-")?, hidden("zz-")?);
            if withheld {
                assert_eq!((&real, &fake), (&vec![Value::Null; 2], &vec![Value::Null; 2]), "{}", name);
            } else {
                assert_eq!((&real, &fake), (&vec![json!(1); 2], &vec![json!(0); 2]), "{}", name);
            }
            for plan in plans(json!({ "sort": "email", "total": false }))? {
                assert_eq!(plan["path"].is_null() && plan["indexes"] == json!([]), withheld, "{}: {}", name, plan);
                assert_eq!((plan["index_entries"].is_null(), plan["millis"].is_null(), plan["estimated_rows"].is_null() || !withheld), (withheld, withheld, true), "{}: {}", name, plan);
            }
            // Index counts on each partition, over REST and GraphQL.
            let rest = server.request_as(Some(key), Method::GET, "/tessellations/customers/indexes", None, &local)?.body;
            let graph = json!({ "query": r#"{ tessellation(name: "customers") { indexes { name documents keys } } }"# });
            let graph = server.request_as(Some(key), Method::POST, "/graphql", Some(&graph), &local)?.body;
            for index in [&rest["indexes"][0], &graph["data"]["tessellation"]["indexes"][0]] {
                assert_eq!(index["name"], "email", "{} {}", rest, graph);
                let expected = if withheld { Value::Null } else { json!(2) };
                assert_eq!((&index["documents"], &index["keys"]), (&expected, &expected), "{}: {}", name, index);
            }
        }
    }
    Ok(())
}
