//! Offline upgrade and isolation check. Use two debug servers so the candidate
//! can talk to the test-only loopback transport. No provider account is involved.
use crate::{compare::memory, MB};
use anyhow::{ensure, Context, Result};
use hexdb_tests::mcp_mock::{text_result, tool, McpReply, SimulatedMcp, CURRENT};
use hexdb_tests::{TestOptions, TestServer};
use reqwest::Method;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const ROOT: &str = "/integrations/mcp/connections";
const N: usize = 250;

pub fn run(args: &[String]) -> Result<()> {
    ensure!(matches!(args.len(), 2 | 3), "usage: hexdb_bench mcp <3.2.6 server> <candidate server> [rounds]");
    let base = Path::new(&args[0]).canonicalize()?;
    let candidate = Path::new(&args[1]).canonicalize()?;
    let rounds = args.get(2).map(|v| v.parse::<usize>()).transpose()?.unwrap_or(3);
    let mut server = TestServer::start_with(TestOptions {
        server_bin: Some(base.clone()),
        ..Default::default()
    })?;
    let id = server.insert("orders", &json!({"status":"open"}))?;
    server.upgrade_to(candidate.clone())?;
    ensure!(server.get_doc("orders", &id)?.context("lost order")?["status"] == "open");
    disabled(&server)?;
    drop(server);
    println!(
        "Upgrade OK. {}. Per round, {} sequential requests and one fresh server per variant.",
        crate::machine(),
        4 * N
    );
    println!("round,variant,ops_per_second,p95_ms,p99_ms,idle_mib,external_calls");
    for round in 0..rounds {
        for offset in 0..3 {
            let variant = (round + offset) % 3;
            let bin = if variant == 0 { &base } else { &candidate };
            sample(bin, round + 1, variant)?;
        }
    }
    Ok(())
}

fn disabled(server: &TestServer) -> Result<()> {
    let res = server.request(Method::GET, ROOT, None, &[])?;
    ensure!(res.status.is_success() && res.body["connections"] == json!([]));
    let res = server.request(Method::POST, &format!("{ROOT}/missing/test"), None, &[])?;
    ensure!(res.status == 403, "expected the global switch to block discovery, got {}", res.status);
    Ok(())
}

fn prepare(server: &TestServer) -> Result<()> {
    let send = |method, path: &str, body: Value| -> Result<Value> {
        let res = server.request(method, path, Some(&body), &[])?;
        ensure!(res.status.is_success(), "{path} {}", res.status);
        Ok(res.body)
    };
    send(Method::PUT, "/config", json!({"changes":{"integrations.mcp.enabled":true}}))?;
    send(
        Method::POST,
        ROOT,
        json!({"id":"learn","label":"Learn","provider":"microsoft-learn","auth":"none"}),
    )?;
    let listing = send(Method::POST, &format!("{ROOT}/learn/discover"), json!({}))?;
    ensure!(listing["operations"][0]["state"] == "new", "loopback mock requires a debug server");
    send(
        Method::PATCH,
        &format!("{ROOT}/learn"),
        json!({"revision":1,"enabled":true,
        "operations":[{"id":"learn.search","fingerprint":listing["operations"][0]["fingerprint"]}]}),
    )?;
    Ok(())
}

fn sample(bin: &Path, round: usize, variant: usize) -> Result<()> {
    let mut search = tool("microsoft_docs_search");
    search["inputSchema"] = json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"]});
    let mock = SimulatedMcp::start(CURRENT, vec![search], 10)?;
    let extra_toml = if variant == 0 {
        String::new()
    } else {
        format!("\n[integrations]\nprivate_networks=true\nmcp_relay=\"{}\"\n", mock.url.trim_end_matches("/mcp"))
    };
    let server = TestServer::start_with(TestOptions {
        server_bin: Some(bin.to_path_buf()),
        extra_toml,
        ..Default::default()
    })?;
    if variant != 0 {
        disabled(&server)?;
    }
    if variant == 2 {
        prepare(&server)?;
    }
    let cycle = |times: &mut Vec<f64>| -> Result<()> {
        let mut t = Instant::now();
        let mut tick = || {
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            t = Instant::now();
        };
        let id = server.insert("orders", &json!({"status":"open","amount":4900}))?;
        tick();
        ensure!(server.get_doc("orders", &id)?.context("missing")?["status"] == "open");
        tick();
        server.patch("orders", &json!({"id":id,"status":"closed"}))?;
        tick();
        server.delete("orders", &id)?;
        tick();
        Ok(())
    };
    for _ in 0..20 {
        cycle(&mut Vec::new())?;
    }
    let idle = memory(server.pid().context("server stopped")?).0 / MB;
    let stop = AtomicBool::new(false);
    let mut times = Vec::with_capacity(4 * N);
    let elapsed = std::thread::scope(|scope| -> Result<Duration> {
        let worker = scope.spawn(|| -> Result<()> {
            if variant == 2 {
                while !stop.load(Ordering::Relaxed) {
                    let answer = text_result(&json!({"results":[{"title":"Retry","contentUrl":"https://learn.microsoft.com/retry"}]}).to_string());
                    mock.queue(McpReply::SlowJson(Duration::from_millis(750), answer));
                    let body = json!({"operation":"learn.search","input":{"query":"Azure retry guidance"}});
                    let res = server.request(Method::POST, &format!("{ROOT}/learn/read"), Some(&body), &[])?;
                    ensure!(res.body["content"]["results"][0]["title"] == "Retry", "slow read failed: {}", res.body["code"]);
                }
            }
            Ok(())
        });
        let work = (|| -> Result<Duration> {
            let start = Instant::now();
            while variant == 2 && mock.count("tools/call") == 0 {
                ensure!(!worker.is_finished() && start.elapsed().as_secs() < 5, "mock read didn't start");
                std::thread::sleep(Duration::from_millis(5));
            }
            let start = Instant::now();
            for _ in 0..N {
                cycle(&mut times)?;
            }
            Ok(start.elapsed())
        })();
        stop.store(true, Ordering::Relaxed);
        worker.join().expect("slow read worker")?;
        work
    })?;
    let calls = mock.count("tools/call");
    ensure!(variant == 2 || mock.received().is_empty(), "unexpected outbound requests");
    times.sort_by(f64::total_cmp);
    let label = ["baseline", "disabled", "slow"][variant];
    println!(
        "{round},{label},{:.1},{:.3},{:.3},{idle:.2},{calls}",
        times.len() as f64 / elapsed.as_secs_f64(),
        times[times.len() * 95 / 100 - 1],
        times[times.len() * 99 / 100 - 1]
    );
    Ok(())
}
