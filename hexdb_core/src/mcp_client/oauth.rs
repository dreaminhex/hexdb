//! Outbound OAuth for registered clients. No refresh tokens, client secrets or
//! PKCE verifiers cross the browser boundary. No provider controls a redirect.
use super::{transport::check_destination, Failure, Limits};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub const CALLBACK: &str = "/integrations/mcp/oauth/callback";
const PENDING: Duration = Duration::from_secs(600);
const MAX_BYTES: usize = 65536;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finish {
    pub state: String,
    pub code: String,
    pub iss: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Server {
    pub issuer: String,
    pub authorize: String,
    pub token: String,
    pub resource: String,
    pub scopes: Vec<String>,
}

pub(super) struct Pending {
    pub user: String,
    pub session: blake3::Hash,
    pub id: String,
    pub revision: u64,
    pub app: blake3::Hash,
    pub callback: String,
    pub server: Server,
    pub verifier: Zeroizing<String>,
    pub created: Instant,
}

#[derive(Default)]
pub(crate) struct SignIns(Mutex<HashMap<String, Pending>>);

fn random() -> Result<String, Failure> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| Failure::Unavailable("nonce"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

impl SignIns {
    pub(crate) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    pub(super) fn forget(&self, id: &str, user: Option<&str>) {
        self.0.lock().unwrap().retain(|_, p| p.id != id || user.is_some_and(|u| u != p.user));
    }

    pub(super) fn begin(&self, mut pending: Pending, client_id: &str) -> Result<String, Failure> {
        let mut url = Url::parse(&pending.server.authorize).map_err(|_| Failure::Blocked)?;
        let state = random()?;
        pending.verifier = Zeroizing::new(random()?);
        let digest = ring::digest::digest(&ring::digest::SHA256, pending.verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(digest.as_ref());
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("client_id", client_id)
                .append_pair("redirect_uri", &pending.callback)
                .append_pair("resource", &pending.server.resource)
                .append_pair("response_type", "code")
                .append_pair("code_challenge_method", "S256")
                .append_pair("code_challenge", &challenge)
                .append_pair("state", &state);
            if !pending.server.scopes.is_empty() {
                q.append_pair("scope", &pending.server.scopes.join(" "));
            }
        }
        let mut all = self.0.lock().unwrap();
        all.retain(|_, p| p.created.elapsed() < PENDING && (pending.id != p.id || pending.user != p.user));
        if all.len() >= 256 {
            return Err(Failure::Throttled(1000));
        }
        all.insert(state, pending);
        Ok(url.into())
    }

    pub(super) fn take(&self, finish: &Finish, user: &str, session: blake3::Hash, id: &str, callback: &str) -> Result<Pending, Failure> {
        let mut all = self.0.lock().unwrap();
        let pending = all.get(&finish.state).ok_or(Failure::Denied)?;
        if pending.user != user || pending.session != session || pending.id != id {
            return Err(Failure::Denied);
        }
        let pending = all.remove(&finish.state).ok_or(Failure::Denied)?;
        if pending.created.elapsed() >= PENDING
            || pending.callback != callback
            || pending.server.issuer != finish.iss
            || finish.code.is_empty()
            || finish.code.len() > 4096
            || !finish.code.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(Failure::Denied);
        }
        Ok(pending)
    }
}

fn allowed_origin(resource: &Url, provider: &str, url: &Url) -> bool {
    let allowed = match provider {
        "atlassian" => Some("auth.atlassian.com"),
        "github" => Some("github.com"),
        "linear" => Some("linear.app"),
        "supabase" => Some("api.supabase.com"),
        "stripe" => Some("connect.stripe.com"),
        _ => None,
    };
    url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
        && (url.origin() == resource.origin() || (url.scheme() == "https" && url.port().is_none() && allowed.is_some() && url.host_str() == allowed))
}

/// Accept only the configured MCP resource and the chosen issuer. Pin each
/// metadata or token destination independently, including after an earlier DNS lookup.
async fn request(url: Url, form: Option<&[(&str, &str)]>, local_mock: bool) -> Result<Value, Failure> {
    let limits = Limits::default();
    let (host, addrs) = check_destination(&url, &[url.host_str().unwrap_or_default().into()], local_mock).await?;
    let client = crate::egress::pinned_builder(&host, &addrs, limits.total)
        .connect_timeout(limits.connect)
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| Failure::Unavailable("client"))?;
    let req = if let Some(fields) = form {
        let mut encoded = Url::parse("form:///").expect("constant URL");
        encoded.query_pairs_mut().extend_pairs(fields.iter().copied());
        client
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(encoded.query().unwrap_or_default().to_owned())
    } else {
        client.get(url)
    };
    let mut response = req
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| Failure::Unavailable("connect"))?;
    match response.status().as_u16() {
        200 => {}
        400 | 401 => return Err(Failure::Reauthorize),
        403 => return Err(Failure::Denied),
        429 => return Err(Failure::throttled(response.headers().get("retry-after").and_then(|v| v.to_str().ok()))),
        300..=399 => return Err(Failure::Blocked),
        _ => return Err(Failure::Unavailable("server_error")),
    }
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(part) = response.chunk().await.map_err(|_| Failure::InvalidResponse)? {
        if bytes.len() + part.len() > MAX_BYTES {
            return Err(Failure::TooLarge);
        }
        bytes.extend_from_slice(&part);
    }
    serde_json::from_slice(&bytes).map_err(|_| Failure::InvalidResponse)
}

pub(super) async fn discover(resource: &Url, provider: &str, scopes: &[&str], local: bool) -> Result<Server, Failure> {
    let mut where_to = resource.clone();
    where_to.set_query(None);
    where_to.set_path(&format!("/.well-known/oauth-protected-resource{}", resource.path().trim_end_matches('/')));
    let meta = request(where_to, None, local).await?;
    if meta["resource"] != resource.as_str() {
        return Err(Failure::Denied);
    }
    let issuer = meta["authorization_servers"]
        .as_array()
        .ok_or(Failure::InvalidResponse)?
        .iter()
        .filter_map(|v| Url::parse(v.as_str()?).ok())
        .find(|url| allowed_origin(resource, provider, url))
        .ok_or(Failure::Blocked)?;
    let mut metadata = issuer.clone();
    metadata.set_path(&format!("/.well-known/oauth-authorization-server{}", issuer.path().trim_end_matches('/')));
    let auth = request(metadata, None, local).await?;
    let iss = auth["issuer"].as_str().ok_or(Failure::InvalidResponse)?;
    if Url::parse(iss).ok().as_ref() != Some(&issuer)
        || !meta["authorization_servers"].as_array().is_some_and(|a| a.iter().any(|s| s == iss))
        || !auth["code_challenge_methods_supported"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "S256"))
    {
        return Err(Failure::Denied);
    }
    let endpoint = |field: &str| {
        let url = auth[field].as_str().and_then(|u| Url::parse(u).ok()).ok_or(Failure::InvalidResponse)?;
        if !allowed_origin(resource, provider, &url) || url.origin() != issuer.origin() {
            return Err(Failure::Blocked);
        }
        Ok(url)
    };
    let authorize = endpoint("authorization_endpoint")?;
    let token = endpoint("token_endpoint")?;
    for url in [&authorize, &token] {
        check_destination(url, &[url.host_str().unwrap_or_default().into()], local).await?;
    }
    Ok(Server {
        issuer: iss.into(),
        authorize: authorize.into(),
        token: token.into(),
        resource: resource.to_string(),
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
    })
}

#[derive(Serialize, Deserialize)]
pub(super) struct Delegated {
    pub server: Server,
    pub refresh: Option<String>,
    pub expires: i64,
    pub app: String,
}

pub(super) enum Exchange<'a> {
    Code(&'a str, &'a Pending),
    Refresh(&'a str),
}

pub(super) async fn exchange(
    server: &Server,
    request_type: Exchange<'_>,
    client_id: &str,
    secret: Option<&str>,
    local: bool,
    sandbox: bool,
) -> Result<(String, Option<String>, i64), Failure> {
    let mut fields = vec![("client_id", client_id), ("resource", server.resource.as_str())];
    if let Some(secret) = secret {
        fields.push(("client_secret", secret));
    }
    match request_type {
        Exchange::Code(code, pending) => fields.extend([
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", pending.verifier.as_str()),
            ("redirect_uri", pending.callback.as_str()),
        ]),
        Exchange::Refresh(token) => fields.extend([("grant_type", "refresh_token"), ("refresh_token", token)]),
    }
    let value = request(Url::parse(&server.token).map_err(|_| Failure::Blocked)?, Some(&fields), local).await?;
    if value.get("resource").is_some_and(|v| v != &server.resource)
        || value.get("iss").is_some_and(|v| v != &server.issuer)
        || (sandbox && value["livemode"] != false)
    {
        return Err(Failure::Denied);
    }
    if let Some(granted) = value.get("scope") {
        let actual: std::collections::BTreeSet<_> = granted.as_str().ok_or(Failure::Denied)?.split_ascii_whitespace().collect();
        if actual != server.scopes.iter().map(String::as_str).collect() {
            return Err(Failure::Denied);
        }
    }
    let token = |key: &str| {
        value[key]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 16384 && s.bytes().all(|c| c.is_ascii_graphic()))
            .map(str::to_owned)
            .ok_or(Failure::Reauthorize)
    };
    if !value["token_type"].as_str().is_some_and(|v| v.eq_ignore_ascii_case("bearer")) {
        return Err(Failure::Reauthorize);
    }
    let ttl = value["expires_in"].as_i64().filter(|n| *n > 0).ok_or(Failure::Reauthorize)?.min(86400);
    Ok((
        token("access_token")?,
        value.get("refresh_token").map(|_| token("refresh_token")).transpose()?,
        jiff::Timestamp::now().as_second() + ttl,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sign_in_is_one_use_and_bound_to_the_actor_issuer_and_callback() {
        let state = SignIns::default();
        let server = Server {
            issuer: "https://auth.example".into(),
            authorize: "https://auth.example/authorize".into(),
            token: "https://auth.example/token".into(),
            resource: "https://mcp.example/mcp".into(),
            scopes: vec!["read".into()],
        };
        let session = blake3::hash(b"session");
        let pending = || Pending {
            session,
            id: "one".into(),
            user: "alice".into(),
            server: server.clone(),
            revision: 1,
            app: blake3::hash(b"sealed"),
            callback: "https://local.example/callback".into(),
            verifier: Default::default(),
            created: Instant::now(),
        };
        let start = || {
            let url = Url::parse(&state.begin(pending(), "app").unwrap()).unwrap();
            let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
            assert_eq!(q["code_challenge_method"], "S256");
            assert_eq!(q["resource"], server.resource);
            assert_eq!(q["code_challenge"].len(), 43);
            assert!(!q.contains_key("code_verifier"));
            Finish {
                state: q["state"].clone(),
                iss: server.issuer.clone(),
                code: "private".into(),
            }
        };
        let finish = start();
        let take = |f: &Finish, user: &str| state.take(f, user, session, "one", "https://local.example/callback");
        assert!(take(&finish, "bob").is_err());
        assert!(state
            .take(&finish, "alice", blake3::hash(b"other"), "one", "https://local.example/callback")
            .is_err());
        assert!(take(&finish, "alice").is_ok());
        assert!(take(&finish, "alice").is_err());
        let mut wrong = start();
        wrong.iss = "https://evil.example".into();
        assert!(take(&wrong, "alice").is_err());
        let other = start();
        assert!(state.take(&other, "alice", session, "one", "https://other.example/callback").is_err());
        let resource = Url::parse("https://mcp.example/mcp").unwrap();
        assert!(!allowed_origin(&resource, "custom", &Url::parse("https://outside.example/token").unwrap()));
    }
}
