//! The integrations performance gate:
//!
//!   cargo run --release -p hexdb_bench -- integrations <3.1.7 hexdb_api> <3.2 hexdb_api> [rounds] [--limit per_second]
//!
//! Four variants on one machine, in rotating order each round, each on a fresh server
//! with the same writes:
//!
//! - `baseline`: the earlier release (A), which has no integrations.
//! - `disabled`: the candidate (B) with no connection or rule.
//! - `idle`: B with a Slack connection and an enabled rule watching both written
//!   tessellations whose filter matches nothing, so every write pays for capture and
//!   nothing is sent.
//! - `active`: B with a rule that matches every write, sending to a simulated Slack that
//!   accepts `--limit` messages a second (20 by default) and answers the rest 429 with
//!   Retry-After, as Slack rate limits a webhook. After the writes it measures the
//!   backlog and how long it takes to drain, and checks every message was posted once
//!   and none dead-lettered.
//!
//! The gate: p95 write latency for `disabled` and `idle` within 5% of `baseline`.

use crate::compare::{concurrent, memory};
use crate::{options, order, percentile, Http, Rng, LIMITS};
use anyhow::{bail, Context, Result};
use hexdb_tests::{SimulatedSlack, TestServer};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const VARIANTS: [&str; 4] = ["baseline", "disabled", "idle", "active"];
const SINGLE: usize = 2000;
const CLIENTS: usize = 8;
const PER_CLIENT: usize = 500;
const SINGLE_OP: &str = "Insert one document";
const CONCURRENT_OP: &str = "Insert, 8 clients";
/// How long the active variant may take to drain before the run fails.
const DRAIN_LIMIT: Duration = Duration::from_secs(1800);

#[derive(Default)]
struct Variant {
    version: String,
    /// Operation -> latencies pooled over rounds, and each round's p95.
    latency: BTreeMap<&'static str, Vec<Duration>>,
    round_p95: BTreeMap<&'static str, Vec<f64>>,
    writes_per_second: Vec<f64>,
    rss_after: Vec<f64>,
    rss_peak: Vec<f64>,
    backlog: Vec<f64>,
    drain_seconds: Vec<f64>,
    throttled: Vec<f64>,
}

pub fn run(args: &[String]) -> Result<()> {
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let limit: u32 = flag("--limit").map(|v| v.parse()).transpose().context("--limit takes messages per second")?.unwrap_or(20).max(1);
    let positional: Vec<&String> = args.iter().enumerate().filter(|(i, a)| !a.starts_with("--") && (*i == 0 || !args[i - 1].starts_with("--"))).map(|(_, a)| a).collect();
    let (Some(a), Some(b)) = (positional.first(), positional.get(1)) else {
        bail!("usage: hexdb_bench integrations <3.1.7 hexdb_api> <3.2 hexdb_api> [rounds] [--limit per_second]");
    };
    let rounds: usize = positional.get(2).map(|r| r.parse()).transpose().context("rounds must be a number")?.unwrap_or(3).max(2);
    let bins = [absolute(a)?, absolute(b)?];
    let mut rng = Rng(7);
    let docs: Vec<Vec<u8>> = (0..SINGLE + CLIENTS * PER_CLIENT + 2).map(|i| serde_json::to_vec(&order(&mut rng, i as u64)).unwrap_or_default()).collect();
    let machine = crate::machine();
    println!("Integrations gate on {machine}:\n  A = {}\n  B = {}\n  {rounds} rounds, Slack limited to {limit}/s", bins[0].display(), bins[1].display());

    let started = Instant::now();
    let mut results: [Variant; 4] = Default::default();
    for round in 0..rounds {
        for k in 0..VARIANTS.len() {
            let which = (k + round) % VARIANTS.len();
            println!("Round {} of {}: {}", round + 1, rounds, VARIANTS[which]);
            let bin = if which == 0 { &bins[0] } else { &bins[1] };
            one(which, bin, &docs, limit, &mut results[which]).with_context(|| format!("round {} {}", round + 1, VARIANTS[which]))?;
        }
    }
    // An unreleased candidate still reports the last release's version: name its commit.
    if results[1].version == results[0].version {
        let commit = std::process::Command::new("git").args(["rev-parse", "--short", "HEAD"]).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        results[1].version = format!("{}+{}", results[1].version, commit);
    }
    let text = report(&machine, &bins, rounds, limit, &results, started.elapsed());
    print!("\n{text}");
    let dir = crate::workspace().join("bench").join("results");
    std::fs::create_dir_all(&dir)?;
    let system = crate::label().unwrap_or_else(|| std::env::consts::OS.to_string());
    let file = dir.join(format!("integrations-{}-{}-{}.md", system, results[0].version, results[1].version));
    std::fs::write(&file, &text)?;
    println!("Wrote {}", file.display());
    Ok(())
}

fn absolute(path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    if !path.is_file() {
        bail!("{} isn't a file (give the path to a hexdb_api binary)", path.display());
    }
    Ok(std::path::absolute(path)?)
}

fn one(which: usize, bin: &Path, docs: &[Vec<u8>], limit: u32, out: &mut Variant) -> Result<()> {
    let slack = SimulatedSlack::start()?;
    let mut opts = options(LIMITS);
    if which >= 2 {
        opts.extra_toml.push_str("\n[integrations]\nslack_hosts = [\"127.0.0.1\"]\nprivate_networks = true\n");
    }
    opts.server_bin = Some(bin.to_path_buf());
    let server = TestServer::start_with(opts)?;
    let pid = server.pid().context("server isn't running")?;
    let http = Http::new(&server)?;
    out.version = http.json(Method::GET, "/health", None).ok().and_then(|h| h["version"].as_str().map(String::from)).unwrap_or_else(|| "unknown".into());

    // Both tessellations exist before any rule (and in every variant alike).
    let (warm, docs) = docs.split_at(2);
    http.expect(Method::POST, "/singles", Some(warm[0].clone()), 201)?;
    http.expect(Method::POST, "/concurrent", Some(warm[1].clone()), 201)?;
    if which >= 2 {
        configure(&server, &slack, which == 3)?;
        if which == 3 {
            slack.limit(Some(limit));
        }
    }

    let (singles, rest) = docs.split_at(SINGLE);
    let mut lat = Vec::with_capacity(SINGLE);
    let started = Instant::now();
    for d in singles {
        let s = Instant::now();
        http.expect(Method::POST, "/singles", Some(d.clone()), 201)?;
        lat.push(s.elapsed());
    }
    let single_took = started.elapsed();
    let started = Instant::now();
    let conc = concurrent(CLIENTS, |t, lat| {
        for d in rest.iter().skip(t * PER_CLIENT).take(PER_CLIENT) {
            let s = Instant::now();
            http.expect(Method::POST, "/concurrent", Some(d.clone()), 201)?;
            lat.push(s.elapsed());
        }
        Ok(())
    })?;
    let conc_took = started.elapsed();
    let written = SINGLE + CLIENTS * PER_CLIENT;
    out.writes_per_second.push(written as f64 / (single_took + conc_took).as_secs_f64());
    for (op, mut samples) in [(SINGLE_OP, lat), (CONCURRENT_OP, conc)] {
        out.round_p95.entry(op).or_default().push(ms(percentile(&mut samples, 0.95)));
        out.latency.entry(op).or_default().extend(samples);
    }
    let (rss, _) = memory(pid);
    out.rss_after.push(rss);

    if which == 3 {
        let status = |http: &Http| -> Result<Value> { Ok(http.json(Method::GET, "/integrations/delivery/0", None)?["status"].clone()) };
        let s = status(&http)?;
        out.backlog.push((s["outbox"].as_u64().unwrap_or(0) + s["active"].as_u64().unwrap_or(0)) as f64);
        let started = Instant::now();
        loop {
            let s = status(&http)?;
            if s["by_state"]["dead_letter"].as_u64().unwrap_or(0) > 0 || s["by_state"]["outcome_unknown"].as_u64().unwrap_or(0) > 0 {
                bail!("a delivery failed while throttled: {}", s["by_state"]);
            }
            if s["outbox"] == 0 && s["active"] == 0 && slack.posted() >= written {
                break;
            }
            if started.elapsed() > DRAIN_LIMIT {
                bail!("the backlog didn't drain in {:?}: {} posted of {written}, {}", DRAIN_LIMIT, slack.posted(), s);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        out.drain_seconds.push(started.elapsed().as_secs_f64());
        if slack.posted() != written {
            bail!("{} messages posted for {written} writes", slack.posted());
        }
        out.throttled.push((slack.count() - slack.posted()) as f64);
    }
    let (_, peak) = memory(pid);
    out.rss_peak.push(peak);
    drop(server);
    Ok(())
}

/// A Slack connection run as a non-administrator reader of both tessellations, and a
/// rule on them that matches every write (`active`) or none (`idle`).
fn configure(server: &TestServer, slack: &SimulatedSlack, active: bool) -> Result<()> {
    let key = server.user_with_roles("integration", json!([{"name":"reader","tessellations":["singles","concurrent"]}]))?;
    let me = server.request_as(Some(&key), Method::GET, "/auth/me", None, &[])?.body;
    let user = me["user_id"].as_str().context("no user id")?;
    let connection = json!({
        "id":"bench", "name":"bench", "provider":"slack", "account_id":"bench", "owner":user, "principal_user_id":user,
        "credential":slack.webhook("bench"), "destination_tessellations":[], "allowed_destinations":["bench"], "enabled":true
    });
    let res = server.request(Method::POST, "/integrations/connections", Some(&connection), &[])?;
    if !res.status.is_success() {
        bail!("creating the connection returned {}: {}", res.status, res.body);
    }
    let filter = if active { json!({}) } else { json!({"status":"never-matches"}) };
    let rule = json!({
        "id":"bench", "name":"Bench", "connection_id":"bench", "event":"document.created", "tessellations":["singles","concurrent"],
        "filter":filter, "fields":["customer"], "destination":"bench", "link":false, "enabled":true
    });
    let res = server.request(Method::POST, "/integrations/rules", Some(&rule), &[])?;
    if !res.status.is_success() {
        bail!("creating the rule returned {}: {}", res.status, res.body);
    }
    Ok(())
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    if v.is_empty() {
        0.0
    } else {
        v[v.len() / 2]
    }
}

fn range(values: &[f64], digits: usize) -> String {
    let lo = values.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    format!("{:.*} ({:.*}-{:.*})", digits, median(values), digits, lo, digits, hi)
}

fn report(machine: &str, bins: &[PathBuf; 2], rounds: usize, limit: u32, results: &[Variant; 4], took: Duration) -> String {
    let mut t = String::new();
    let _ = writeln!(t, "# Integrations performance gate: HexDB {} vs {}\n", results[0].version, results[1].version);
    let _ = writeln!(t, "Machine: {machine}. {rounds} rounds, rotating the order of the four variants; {:.0} s in all.\n", took.as_secs_f64());
    let _ = writeln!(t, "- A (baseline): HexDB {} (`{}`)", results[0].version, bins[0].display());
    let _ = writeln!(t, "- B (disabled, idle, active): HexDB {} (`{}`)\n", results[1].version, bins[1].display());
    let _ = writeln!(
        t,
        "Run with `cargo run --release -p hexdb_bench -- integrations <A> <B> {rounds} --limit {limit}`. Each variant writes {SINGLE} documents one at a time, then {} from {CLIENTS} clients, to a fresh single-hex server. `idle` has a Slack connection and an enabled rule on both tessellations that matches nothing; `active` has a rule that matches every write and a simulated Slack accepting {limit} messages a second, answering the rest 429 with Retry-After: 1.\n",
        CLIENTS * PER_CLIENT
    );
    let _ = writeln!(t, "## Write latency (ms, all rounds pooled)\n");
    let _ = writeln!(t, "| Variant | {SINGLE_OP} p50 / p95 / p99 | p95 per round, median (range) | p95 vs baseline | {CONCURRENT_OP} p50 / p95 / p99 | p95 per round, median (range) | p95 vs baseline |");
    let _ = writeln!(t, "| --- | --- | --- | --- | --- | --- | --- |");
    let p95 = |v: &Variant, op: &str| v.latency.get(op).map(|s| ms(percentile(&mut s.clone(), 0.95))).unwrap_or(0.0);
    let mut gate = Vec::new();
    for (i, v) in results.iter().enumerate() {
        let mut row = format!("| {} |", VARIANTS[i]);
        for op in [SINGLE_OP, CONCURRENT_OP] {
            let mut s = v.latency.get(op).cloned().unwrap_or_default();
            let (p50, p95v, p99) = (ms(percentile(&mut s, 0.50)), ms(percentile(&mut s, 0.95)), ms(percentile(&mut s, 0.99)));
            let change = (p95v / p95(&results[0], op) - 1.0) * 100.0;
            let _ = write!(row, " {p50:.2} / {p95v:.2} / {p99:.2} | {} | {} |", range(v.round_p95.get(op).map(Vec::as_slice).unwrap_or(&[]), 2), if i == 0 { "-".into() } else { format!("{change:+.1}%") });
            if i == 1 || i == 2 {
                gate.push((VARIANTS[i], op, change));
            }
        }
        let _ = writeln!(t, "{row}");
    }
    let _ = writeln!(t, "\n## Throughput and memory (median of rounds, with the range)\n");
    let _ = writeln!(t, "| Variant | Writes/s | RSS after writes (MB) | Peak RSS (MB) |");
    let _ = writeln!(t, "| --- | --- | --- | --- |");
    for (i, v) in results.iter().enumerate() {
        let mb = |x: &[f64]| x.iter().map(|b| b / crate::MB).collect::<Vec<_>>();
        let _ = writeln!(t, "| {} | {} | {} | {} |", VARIANTS[i], range(&v.writes_per_second, 0), range(&mb(&v.rss_after), 1), range(&mb(&v.rss_peak), 1));
    }
    let a = &results[3];
    let _ = writeln!(t, "\n## Active, throttled destination\n");
    let _ = writeln!(t, "| Measure | Median (range) |");
    let _ = writeln!(t, "| --- | --- |");
    let _ = writeln!(t, "| Backlog when the writes finished (captured, not yet sent) | {} |", range(&a.backlog, 0));
    let _ = writeln!(t, "| Drain time after the writes (s) | {} |", range(&a.drain_seconds, 1));
    let _ = writeln!(t, "| 429 answers from the simulated Slack | {} |", range(&a.throttled, 0));
    let _ = writeln!(t, "\nEvery round posted exactly one message per write, with no dead letters and no outcome unknown.\n");
    let _ = writeln!(t, "## Gate\n");
    for (variant, op, change) in &gate {
        let _ = writeln!(t, "- {variant}, {op}: p95 {change:+.1}% vs baseline: {}", if *change < 5.0 { "met (under 5%)" } else { "MISSED (5% or more)" });
    }
    t
}
