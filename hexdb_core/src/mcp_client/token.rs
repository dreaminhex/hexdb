// HexDB Core MCP client: access tokens for a service account
//
// OAuth 2.0 client credentials: the ID and secret go to the provider's token address in
// a form or Basic header, and a short-lived access token comes back. Only the token is sent to the MCP
// server. The address comes from the provider catalog, never from a request or from
// anything a server says, and is called under the same rules as the server itself.

use super::transport::{check_destination, Failure, Limits};
use crate::egress;
use crate::lattice_config::Secret;
use reqwest::Url;
use serde_json::Value;
use std::time::Duration;

/// Longest answer read from a token address.
const MAX_BODY: usize = 64 * 1024;
/// How long a token is used when the provider doesn't say.
const DEFAULT_LIFETIME: Duration = Duration::from_secs(300);
/// Longest a token is kept, whatever the provider says.
const MAX_LIFETIME: Duration = Duration::from_secs(24 * 3600);

/// Exchange a service account's ID and secret for an access token, and how long it lasts.
pub async fn client_credentials(
    provider: &str,
    token_url: &Url,
    client_id: &Secret,
    client_secret: &Secret,
    private_networks: bool,
    limits: &Limits,
) -> Result<(Secret, Duration), Failure> {
    let work = exchange(provider, token_url, client_id, client_secret, private_networks, limits);
    tokio::time::timeout(limits.total, work).await.unwrap_or(Err(Failure::Timeout))
}

async fn exchange(provider: &str, token_url: &Url, client_id: &Secret, client_secret: &Secret, private_networks: bool, limits: &Limits) -> Result<(Secret, Duration), Failure> {
    let host = token_url.host_str().unwrap_or_default().to_string();
    let (host, addrs) = check_destination(token_url, &[host], private_networks).await?;
    let client = egress::pinned_builder(&host, &addrs, limits.total)
        .connect_timeout(limits.connect)
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| Failure::Unavailable("client"))?;
    let mut form = Url::parse("form:///").expect("a constant");
    form.query_pairs_mut().append_pair("grant_type", "client_credentials");
    let request = client.post(token_url.clone());
    let request = match provider {
        "mongodb-atlas" => request.basic_auth(client_id.expose(), Some(client_secret.expose())),
        "atlassian" => {
            form.query_pairs_mut().append_pair("client_id", client_id.expose()).append_pair("client_secret", client_secret.expose());
            request
        }
        _ => return Err(Failure::Denied),
    };
    let mut response = request
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .body(form.query().unwrap_or_default().to_string())
        .send()
        .await
        .map_err(|e| if e.is_timeout() { Failure::Timeout } else { Failure::Unavailable("connect") })?;
    match response.status().as_u16() {
        200 => {}
        // RFC 6749 answers a wrong ID or secret with either.
        400 | 401 => return Err(Failure::Reauthorize),
        403 => return Err(Failure::Denied),
        429 => {
            return Err(Failure::throttled(
                response.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()),
            ))
        }
        300..=399 => return Err(Failure::Blocked),
        500..=599 => return Err(Failure::Unavailable("server_error")),
        _ => return Err(Failure::InvalidResponse),
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unavailable("interrupted"))? {
        if body.len() + chunk.len() > MAX_BODY {
            return Err(Failure::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    parse(provider, &serde_json::from_slice(&body).map_err(|_| Failure::InvalidResponse)?)
}

fn parse(provider: &str, body: &Value) -> Result<(Secret, Duration), Failure> {
    let token = body["access_token"]
        .as_str()
        .filter(|t| !t.is_empty() && t.bytes().all(|c| c.is_ascii_graphic()))
        .ok_or(Failure::InvalidResponse)?;
    if let Some(scope) = body.get("scope") {
        let granted: std::collections::BTreeSet<_> = scope.as_str().ok_or(Failure::Denied)?.split_ascii_whitespace().collect();
        let expected = super::store::PROVIDERS.iter().find(|p| p.id == provider).ok_or(Failure::Denied)?.scopes;
        if granted != expected.iter().copied().collect() {
            return Err(Failure::Denied);
        }
    }
    if body
        .get("token_type")
        .is_some_and(|kind| !kind.as_str().is_some_and(|k| k.eq_ignore_ascii_case("bearer")))
    {
        return Err(Failure::InvalidResponse);
    }
    let lifetime = match body.get("expires_in") {
        None => DEFAULT_LIFETIME,
        Some(value) => Duration::from_secs(value.as_u64().filter(|seconds| *seconds > 0).ok_or(Failure::Reauthorize)?),
    }
    .min(MAX_LIFETIME);
    Ok((Secret::from_env(token), lifetime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn token_answers_are_read_strictly() {
        let parse = |body: &Value| super::parse("atlassian", body);
        let (token, lifetime) = parse(&json!({ "access_token": "abc", "expires_in": 3600, "token_type": "Bearer" })).unwrap();
        assert_eq!((token.expose(), lifetime), ("abc", Duration::from_secs(3600)));
        assert_eq!(parse(&json!({ "access_token": "abc" })).unwrap().1, DEFAULT_LIFETIME);
        assert_eq!(parse(&json!({ "access_token": "abc", "expires_in": u64::MAX })).unwrap().1, MAX_LIFETIME);
        for unexpected in [
            "read:me",
            "read:me read:account read:jira:agent-interface read:confluence:agent-interface write:jira",
        ] {
            assert_eq!(parse(&json!({"access_token":"abc","scope":unexpected})).err(), Some(Failure::Denied));
        }
        for expired in [json!(0), json!(-1), json!(null), json!("0")] {
            assert_eq!(
                parse(&json!({ "access_token": "abc", "expires_in": expired })).err(),
                Some(Failure::Reauthorize)
            );
        }
        for bad in [
            json!({}),
            json!({ "access_token": "" }),
            json!({ "access_token": "a\r\nb" }),
            json!({ "access_token": "abc", "token_type": "mac" }),
            json!({ "error": "invalid_client" }),
        ] {
            assert_eq!(parse(&bad).err(), Some(Failure::InvalidResponse), "{bad}");
        }
    }
}
