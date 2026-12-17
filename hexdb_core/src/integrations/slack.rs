// HexDB Core Integrations: the Slack adapter
//
// A Slack connection's credential is an incoming webhook URL, bound by Slack to one
// channel. The adapter posts one message per delivery: the rule's name, then each
// approved field on a line, then (if the rule asks for it) a link to the document in
// the admin UI, which needs a normal sign-in to open.
//
// Everything in the message is escaped for Slack's markup, so a field value can't
// mention a channel or a user, or make a link. Link previews are off.
//
// The webhook is called the way other outgoing webhooks are (see `crate::egress`): its
// host must be on the allowlist (`integrations.slack_hosts`), every address it resolves
// to must be public unless `integrations.private_networks` allows otherwise, the
// connection is pinned to the checked address, and redirects aren't followed.
//
// What Slack answers decides what happens next:
//
//   200                  delivered
//   429                  retried after Slack's Retry-After
//   503                  retried: Slack didn't take the message
//   400 to 499           dead letter, with Slack's reason (an archived or deleted
//                        channel, a revoked webhook): fix the connection, then replay
//   other 5xx, a timeout,
//   a broken response    outcome unknown: Slack may have posted it
//   no connection made   retried: nothing was sent
//
// Neither the webhook URL nor a field value is ever logged or kept: attempts record
// only the outcome's code.

use super::{AdapterInput, AdapterOutcome, DeliveryAdapter};
use crate::config::IntegrationsConfig;
use crate::lattice_config::Secret;
use reqwest::Url;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// Longest message text; Slack takes more, but a notification should be short.
const MAX_TEXT: usize = 3_000;
/// Longest single value.
const MAX_VALUE: usize = 500;
/// How long a send may take. The worker gives up at 30 seconds and calls the outcome
/// unknown; this ends sooner so the adapter can say why.
const SEND_TIMEOUT: Duration = Duration::from_secs(20);
/// Slack's error text, when longer than this, isn't one of its reasons.
const MAX_REASON: usize = 64;

/// Slack's reasons for refusing a message that an operator can act on.
const REASONS: &[&str] = &[
    "channel_not_found",
    "channel_is_archived",
    "no_service",
    "invalid_token",
    "action_prohibited",
    "posting_to_general_channel_denied",
    "invalid_payload",
    "no_text",
    "too_many_attachments",
    "user_not_found",
];

/// The error codes this adapter may report, beyond the shared ones and HTTP statuses.
pub(super) fn is_error_code(code: &str) -> bool {
    REASONS.contains(&code) || code == "destination_blocked"
}

/// What an operator should do about a delivery in this state with this code.
pub(super) fn recovery(code: &str) -> Option<&'static str> {
    Some(match code {
        "channel_not_found" | "no_service" | "invalid_token" => {
            "The webhook no longer works (the channel or the Slack app was removed). Create a new incoming webhook, rotate the connection's credential, then replay."
        }
        "channel_is_archived" => "The channel is archived. Unarchive it, or rotate the connection's credential to a webhook for another channel, then replay.",
        "action_prohibited" | "posting_to_general_channel_denied" => {
            "The workspace doesn't allow this app to post in the channel. Change the channel's settings or use another channel's webhook, then replay."
        }
        "destination_blocked" => "The webhook's host isn't allowed (integrations.slack_hosts) or isn't a public address. Fix the connection's credential, then replay.",
        "invalid_payload" | "no_text" | "too_many_attachments" | "user_not_found" => "Slack refused the message. Check the rule's fields, then replay or discard.",
        _ => return None,
    })
}

/// Check a Slack incoming webhook URL when it's saved. It's the credential, so errors
/// never repeat it.
pub(super) fn check_webhook(url: &str, config: &IntegrationsConfig) -> Result<Url, &'static str> {
    let parsed = Url::parse(url.trim()).map_err(|_| "A Slack credential is an incoming webhook URL.")?;
    match parsed.scheme() {
        "https" => {}
        "http" if config.private_networks => {}
        _ => return Err("A Slack webhook URL must use https."),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err("A Slack webhook URL has no user name, password or fragment.");
    }
    let host = parsed.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if !config.slack_hosts.iter().any(|allowed| allowed.eq_ignore_ascii_case(&host)) {
        return Err("A Slack webhook URL must be on an allowed host (integrations.slack_hosts).");
    }
    let mut segments = parsed.path_segments().ok_or("A Slack webhook URL looks like https://hooks.slack.com/services/T…/B…/….")?;
    if segments.next() != Some("services") || segments.filter(|s| !s.is_empty()).count() < 3 {
        return Err("A Slack webhook URL looks like https://hooks.slack.com/services/T…/B…/….");
    }
    if crate::lattice_config::is_metadata_host(url) {
        return Err("A Slack webhook URL can't point at a cloud metadata service.");
    }
    Ok(parsed)
}

/// Escape text for Slack's markup: `&`, `<` and `>` are all it treats specially, and
/// with them escaped, `<!channel>`, `<@U123>` and `<https://…|text>` stay plain text.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// At most `max` characters, with an ellipsis when cut.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Each leaf of the approved fields as (dotted path, value).
fn leaves(prefix: &str, value: &Value, out: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, value) in map {
                let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
                leaves(&path, value, out);
            }
        }
        Value::String(s) => out.push((prefix.to_string(), s.clone())),
        other => out.push((prefix.to_string(), other.to_string())),
    }
}

/// The message for one delivery: only the approved fields, escaped.
pub(super) fn message(input: &AdapterInput) -> Value {
    let mut lines = vec![format!("*{}*", escape(&cut(&input.title, 150)))];
    let mut fields = Vec::new();
    leaves("", &input.fields, &mut fields);
    for (path, value) in &fields {
        lines.push(format!("*{}*: {}", escape(path), escape(&cut(value, MAX_VALUE))));
    }
    let mut text = cut(&lines.join("\n"), MAX_TEXT);
    // The link matters more than the end of the fields.
    if let Some(link) = input.link.as_deref().filter(|l| Url::parse(l).is_ok_and(|u| matches!(u.scheme(), "https" | "http"))) {
        let link = format!("\n<{}|Open in HexDB>", link.replace('|', "%7C").replace('>', "%3E").replace('<', "%3C"));
        text = format!("{}{}", cut(&text, MAX_TEXT.saturating_sub(link.chars().count())), link);
    }
    for (_, value) in fields {
        crate::sealed::wipe(Value::String(value));
    }
    json!({ "text": text, "unfurl_links": false, "unfurl_media": false })
}

/// Posts to a connection's incoming webhook.
pub struct SlackAdapter {
    config: IntegrationsConfig,
}

impl SlackAdapter {
    pub fn new(config: &IntegrationsConfig) -> Self {
        SlackAdapter { config: config.clone() }
    }

    async fn send(&self, input: &AdapterInput, credential: &Secret) -> AdapterOutcome {
        let dead = |code: &str| AdapterOutcome::DeadLetter { error_code: code.into() };
        let Ok(url) = check_webhook(credential.expose(), &self.config) else { return dead("destination_blocked") };
        let (host, addrs) = match crate::egress::check(&url, self.config.private_networks, "integrations.private_networks").await {
            Ok(checked) => checked,
            // A name that doesn't resolve now may later; an address that isn't allowed won't be.
            Err(_) if crate::egress::resolve(&url).await.is_err() => return AdapterOutcome::Retry { error_code: "network_error".into(), retry_after_ms: 60_000 },
            Err(_) => return dead("destination_blocked"),
        };
        let Ok(client) = crate::egress::pinned_client(&host, addrs[0], SEND_TIMEOUT) else {
            return AdapterOutcome::Retry { error_code: "network_error".into(), retry_after_ms: 60_000 };
        };
        let body = message(input);
        let sent = client.post(url).json(&body).send().await;
        crate::sealed::wipe(body);
        let response = match sent {
            Ok(response) => response,
            // Nothing reached Slack.
            Err(e) if e.is_connect() => return AdapterOutcome::Retry { error_code: "network_error".into(), retry_after_ms: 30_000 },
            Err(e) if e.is_timeout() => return AdapterOutcome::OutcomeUnknown { error_code: "timeout".into() },
            // The request may have been read and acted on.
            Err(_) => return AdapterOutcome::OutcomeUnknown { error_code: "interrupted".into() },
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|seconds| seconds.saturating_mul(1000));
        match status {
            200..=299 => AdapterOutcome::Delivered { receipt: None },
            429 => AdapterOutcome::Retry { error_code: "429".into(), retry_after_ms: retry_after.unwrap_or(60_000) },
            503 => AdapterOutcome::Retry { error_code: "503".into(), retry_after_ms: retry_after.unwrap_or(30_000) },
            400..=499 => {
                // Slack's reason is a short word; anything else is reported by status only.
                let text = tokio::time::timeout(Duration::from_secs(5), response.text()).await.ok().and_then(Result::ok).unwrap_or_default();
                let reason = text.trim();
                if reason.len() <= MAX_REASON && REASONS.contains(&reason) {
                    dead(reason)
                } else {
                    dead(&status.to_string())
                }
            }
            _ => AdapterOutcome::OutcomeUnknown { error_code: if (100..=599).contains(&status) { status.to_string() } else { "invalid_response".into() } },
        }
    }
}

impl DeliveryAdapter for SlackAdapter {
    fn deliver<'a>(&'a self, input: &'a AdapterInput, credential: &'a Secret) -> Pin<Box<dyn Future<Output = AdapterOutcome> + Send + 'a>> {
        Box::pin(self.send(input, credential))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn input(fields: Value, link: Option<&str>) -> AdapterInput {
        AdapterInput {
            event_id: "e".into(),
            connection_id: "slack".into(),
            connection_revision: 1,
            rule_id: "leads".into(),
            rule_revision: 1,
            operation: "document.created".into(),
            title: "New lead".into(),
            link: link.map(str::to_string),
            fields,
            destination_ref: "sales".into(),
        }
    }

    fn local() -> IntegrationsConfig {
        IntegrationsConfig { slack_hosts: vec!["127.0.0.1".into()], private_networks: true, ..Default::default() }
    }

    #[test]
    fn only_slack_webhooks_on_allowed_hosts_are_accepted() {
        let config = IntegrationsConfig::default();
        assert!(check_webhook("https://hooks.slack.com/services/T0/B0/secret", &config).is_ok());
        assert!(check_webhook("https://HOOKS.slack.com/services/T0/B0/secret", &config).is_ok());
        for bad in [
            "http://hooks.slack.com/services/T0/B0/secret",
            "https://hooks.slack.com.evil.example/services/T0/B0/secret",
            "https://evil.example/services/T0/B0/secret",
            "https://user:pass@hooks.slack.com/services/T0/B0/secret",
            "https://hooks.slack.com/services/T0/B0/secret#x",
            "https://hooks.slack.com/triggers/T0/1/secret",
            "https://hooks.slack.com/services/T0",
            "webhook-secret",
            "http://127.0.0.1:9/services/T/B/x",
        ] {
            let error = check_webhook(bad, &config).unwrap_err();
            assert!(!error.contains("secret") && !error.contains("evil"), "the error repeats the URL: {error}");
        }
        // A local receiver needs both the host on the list and private networks allowed.
        assert!(check_webhook("http://127.0.0.1:9/services/T/B/x", &local()).is_ok());
        let https_only = IntegrationsConfig { slack_hosts: vec!["127.0.0.1".into()], ..Default::default() };
        assert!(check_webhook("http://127.0.0.1:9/services/T/B/x", &https_only).is_err());
    }

    #[test]
    fn a_message_holds_only_the_approved_fields_escaped_against_mentions_and_links() {
        let fields = json!({ "name": "<!channel> & <@U123> <https://evil.example|click>", "deal": { "amount": 12 }, "tags": ["a"] });
        let text = message(&input(fields, Some("https://db.example/ui/documents?tessellation=leads&id=01J"))).to_string();
        let body: Value = serde_json::from_str(&text).unwrap();
        let text = body["text"].as_str().unwrap();
        assert!(text.starts_with("*New lead*\n"), "{text}");
        assert!(text.contains("*name*: &lt;!channel&gt; &amp; &lt;@U123&gt; &lt;https://evil.example|click&gt;"), "{text}");
        assert!(text.contains("*deal.amount*: 12") && text.contains("*tags*: [\"a\"]"), "{text}");
        assert!(!text.contains("<!channel>") && !text.contains("<@U123>") && !text.contains("<https://evil"), "{text}");
        assert!(text.ends_with("\n<https://db.example/ui/documents?tessellation=leads&id=01J|Open in HexDB>"), "{text}");
        assert_eq!((body["unfurl_links"].as_bool(), body["unfurl_media"].as_bool()), (Some(false), Some(false)));
        // Long values are cut and the link survives.
        let long = message(&input(json!({ "notes": "x".repeat(10_000), "more": "y".repeat(10_000) }), Some("https://db.example/ui/documents")));
        let text = long["text"].as_str().unwrap();
        assert!(text.chars().count() <= MAX_TEXT && text.ends_with("|Open in HexDB>"), "{}", text.chars().count());
        // Without a link, none; a link that isn't http(s) is dropped.
        assert!(!message(&input(json!({ "a": 1 }), None))["text"].as_str().unwrap().contains("Open in HexDB"));
        assert!(!message(&input(json!({ "a": 1 }), Some("javascript:alert(1)")))["text"].as_str().unwrap().contains("Open in HexDB"));
    }

    /// A simulated Slack: answers each request with the next reply, and keeps what it got.
    /// `None` reads the request and closes the connection without answering.
    async fn slack(replies: Vec<Option<&'static str>>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/services/T0/B0/secret-token", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut got = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                // Headers, then the body by its length.
                loop {
                    let n = stream.read(&mut chunk).await.unwrap();
                    buffer.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buffer).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                        if buffer.len() >= end + 4 + length || n == 0 {
                            break;
                        }
                    }
                }
                got.push(String::from_utf8_lossy(&buffer).to_string());
                if let Some(reply) = reply {
                    stream.write_all(reply.as_bytes()).await.unwrap();
                }
                drop(stream);
            }
            got
        });
        (url, task)
    }

    fn reply(status: &str, headers: &str, body: &str) -> &'static str {
        Box::leak(format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n{body}", body.len()).into_boxed_str())
    }

    #[tokio::test]
    async fn slack_answers_become_the_right_outcome() {
        let cases: Vec<(Option<&'static str>, &str)> = vec![
            (Some(reply("200 OK", "", "ok")), "delivered"),
            (Some(reply("429 Too Many Requests", "retry-after: 7\r\n", "rate_limited")), "retry:429:7000"),
            (Some(reply("503 Service Unavailable", "", "")), "retry:503:30000"),
            (Some(reply("404 Not Found", "", "no_service")), "dead:no_service"),
            (Some(reply("410 Gone", "", "channel_is_archived")), "dead:channel_is_archived"),
            (Some(reply("404 Not Found", "", "channel_not_found")), "dead:channel_not_found"),
            (Some(reply("403 Forbidden", "", "invalid_token")), "dead:invalid_token"),
            (Some(reply("400 Bad Request", "", "<html>something else</html>")), "dead:400"),
            (Some(reply("500 Internal Server Error", "", "rollup_error")), "unknown:500"),
            // Slack read the message and the connection dropped: it may have posted it.
            (None, "unknown:interrupted"),
        ];
        let replies = cases.iter().map(|(r, _)| *r).collect();
        let (url, server) = slack(replies).await;
        let adapter = SlackAdapter::new(&local());
        let credential = Secret::from_env(&url);
        for (_, expected) in &cases {
            let outcome = adapter.deliver(&input(json!({ "name": "Ada" }), None), &credential).await;
            assert!(super::super::valid_adapter_outcome(&outcome), "{outcome:?}");
            let outcome = match outcome {
                AdapterOutcome::Delivered { .. } => "delivered".to_string(),
                AdapterOutcome::Retry { error_code, retry_after_ms } => format!("retry:{error_code}:{retry_after_ms}"),
                AdapterOutcome::DeadLetter { error_code } => format!("dead:{error_code}"),
                AdapterOutcome::OutcomeUnknown { error_code } => format!("unknown:{error_code}"),
            };
            assert_eq!(&outcome, expected);
        }
        let got = server.await.unwrap();
        assert_eq!(got.len(), cases.len());
        assert!(got[0].starts_with("POST /services/T0/B0/secret-token "), "{}", got[0]);
        assert!(got[0].contains("\"text\":\"*New lead*\\n*name*: Ada\""), "{}", got[0]);
    }

    #[tokio::test]
    async fn nothing_is_sent_to_a_blocked_or_unreachable_webhook() {
        let input = input(json!({ "name": "Ada" }), None);
        // Not an allowed host, or a private address without private networks allowed.
        let public_only = IntegrationsConfig { slack_hosts: vec!["127.0.0.1".into()], ..Default::default() };
        for (config, url) in [
            (IntegrationsConfig::default(), "https://evil.example/services/T/B/x"),
            (public_only, "https://127.0.0.1:9/services/T/B/x"),
        ] {
            let outcome = SlackAdapter::new(&config).deliver(&input, &Secret::from_env(url)).await;
            assert!(matches!(outcome, AdapterOutcome::DeadLetter { ref error_code } if error_code == "destination_blocked"), "{outcome:?}");
        }
        // Nobody listening: nothing was sent, so it's retried.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let outcome = SlackAdapter::new(&local()).deliver(&input, &Secret::from_env(&format!("http://127.0.0.1:{port}/services/T/B/x"))).await;
        assert!(matches!(outcome, AdapterOutcome::Retry { ref error_code, .. } if error_code == "network_error"), "{outcome:?}");
    }
}
