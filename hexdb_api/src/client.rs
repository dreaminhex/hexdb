// HexDB API: the client's address
//
// The client address drives sign-in throttling and appears in request and
// audit logs. By default it is the TCP peer. Behind a reverse proxy every
// request would come from the proxy, so `network.trusted_proxies` lists the
// proxies (addresses or CIDR ranges) whose `X-Forwarded-For` header is
// believed: walking the header from the right (the hop nearest to us), the
// first address that isn't a trusted proxy is the client. Requests from
// anywhere else keep their TCP peer address, so clients can't spoof it.
//
// On Fly.io, Fly Proxy supplies `Fly-Client-IP` for the original browser.
// HexDB trusts that header only while running with Fly machine/app environment.
//
// A trusted proxy that terminates TLS (Fly, a load balancer, nginx) says so
// with `X-Forwarded-Proto: https`. HexDB then marks the session cookie
// `Secure` and sends HSTS, as it does when it serves TLS itself, so a browser
// never sends the cookie over plain HTTP.

use axum::{
    extract::{ConnectInfo, FromRequestParts, Request, State},
    http::{request::Parts, HeaderMap},
    middleware::Next,
    response::Response,
};
use hexdb_core::blocklist::Cidr;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

/// The resolved client address of a request.
#[derive(Debug, Clone)]
pub struct ClientIp(pub String);

/// True if the client reached this server over HTTPS (its own TLS, or a
/// trusted proxy's), for URLs the server gives out.
#[derive(Debug, Clone, Copy)]
pub struct ViaHttps(pub bool);

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(parts.extensions.get::<ClientIp>().cloned().unwrap_or_else(|| ClientIp(peer(&parts.extensions).map(|ip| ip.to_string()).unwrap_or_else(|| "unknown".into()))))
    }
}

fn peer(extensions: &axum::http::Extensions) -> Option<IpAddr> {
    extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip())
}

/// The configured trusted proxies.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxies(Vec<Cidr>);

impl TrustedProxies {
    /// Parse `network.trusted_proxies`; names the first invalid entry.
    pub fn parse(entries: &[String]) -> Result<Self, String> {
        entries
            .iter()
            .map(|e| Cidr::parse(e).ok_or_else(|| format!("network.trusted_proxies: '{}' is not an IP address or CIDR range", e)))
            .collect::<Result<Vec<_>, _>>()
            .map(TrustedProxies)
    }

    pub fn trusts(&self, ip: IpAddr) -> bool {
        self.0.iter().any(|c| c.contains(ip))
    }

    /// True if a trusted proxy says the client connected over HTTPS.
    pub fn says_https(&self, peer: IpAddr, headers: &HeaderMap) -> bool {
        self.trusts(peer)
            && headers
                .get_all("x-forwarded-proto")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(','))
                .next_back()
                .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
    }

    /// The client address for a request from `peer` with these headers.
    pub fn resolve(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        if !self.trusts(peer) {
            return peer;
        }
        let hops: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let mut client = peer;
        for hop in hops.iter().rev() {
            // A malformed entry ends the chain; the last good hop is used.
            let Ok(ip) = hop.parse::<IpAddr>() else { break };
            client = ip;
            if !self.trusts(ip) {
                break;
            }
        }
        client
    }
}

/// Fly Proxy puts the original browser address in this header and overwrites
/// it at the edge. It is only trusted here when the process has Fly's
/// machine/app environment, never from an arbitrary sender.
fn fly_client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    headers
        .get("fly-client-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

fn running_on_fly() -> bool {
    std::env::var_os("FLY_APP_NAME").is_some() || std::env::var_os("FLY_MACHINE_ID").is_some()
}

fn resolved_address(peer: Option<IpAddr>, headers: &HeaderMap, proxies: &TrustedProxies) -> String {
    match peer {
        Some(peer) => {
            if running_on_fly() {
                if let Some(ip) = fly_client_ip(headers) {
                    return ip.to_string();
                }
            }
            proxies.resolve(peer, headers).to_string()
        }
        None => "unknown".into(),
    }
}

fn reached_https(peer: Option<IpAddr>, headers: &HeaderMap, proxies: &TrustedProxies) -> bool {
    peer.is_some_and(|peer| {
        proxies.says_https(peer, headers)
            || running_on_fly()
                && headers
                    .get_all("x-forwarded-proto")
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .flat_map(|v| v.split(','))
                    .next_back()
                    .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
    })
}

/// Record the client address on every request (see the module comment). A
/// request forwarded by a replica carries the original client's address,
/// believed only with a valid lattice signature (see `crate::forward`).
pub async fn resolve_client(
    State((proxies, engine)): State<(Arc<TrustedProxies>, Arc<hexdb_core::engine::HexDBEngine>)>,
    mut request: Request,
    next: Next,
) -> Response {
    use crate::forward::{signed_target, Forwarded, FORWARDED_FOR_HEADER, FORWARD_SIGNATURE_HEADER};
    let peer_ip = peer(request.extensions());
    let mut address = resolved_address(peer_ip, request.headers(), &proxies);
    let https = reached_https(peer_ip, request.headers(), &proxies);
    // The public host a trusted proxy reports (`same_origin` checks Origin against it);
    // from anyone else the header is dropped, so it can't be spoofed.
    let trusted_proxy = peer_ip.is_some_and(|peer| proxies.trusts(peer))
        || (running_on_fly() && fly_client_ip(request.headers()).is_some());
    if !trusted_proxy {
        request.headers_mut().remove("x-forwarded-host");
    }
    let forwarded_for = request.headers().get(FORWARDED_FOR_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string);
    let signature = request.headers().get(FORWARD_SIGNATURE_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string);
    // The partition epoch the sender routed by (2.6 and later, with partitioning on); covered by the signature.
    let epoch = request.headers().get(hexdb_core::partitioning::PARTITION_EPOCH_HEADER).map(|v| v.to_str().ok().and_then(|v| v.parse::<u64>().ok()));
    if let (Some(client), Some(signature)) = (forwarded_for, signature) {
        let target = request.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
        let method = request.method().as_str().to_string();
        // A header that isn't a number can't match any signature.
        let valid = epoch != Some(None) && engine.lattice_keys.verify_request(&signature, &method, &signed_target(&target, &client, epoch.flatten()), b"", &engine.lattice_nonces);
        if valid {
            address = client;
            request.extensions_mut().insert(Forwarded);
            if let Some(Some(epoch)) = epoch {
                request.extensions_mut().insert(crate::forward::PartitionEpoch(epoch));
            }
            request.extensions_mut().insert(crate::forward::ForwardSignature(signature));
        } else {
            tracing::warn!("🚫 Ignoring a forwarded-request header without a valid lattice signature.");
        }
    }
    request.headers_mut().remove(FORWARDED_FOR_HEADER);
    request.headers_mut().remove(FORWARD_SIGNATURE_HEADER);
    request.headers_mut().remove(hexdb_core::partitioning::PARTITION_EPOCH_HEADER);
    request.extensions_mut().insert(ClientIp(address));
    request.extensions_mut().insert(ViaHttps(https || engine.config.tls.enabled()));
    let mut response = next.run(request).await;
    if https && !engine.config.tls.enabled() {
        secure_behind_proxy(response.headers_mut());
    }
    response
}

/// Mark session cookies `Secure` and add HSTS, for a request a trusted proxy
/// received over HTTPS.
fn secure_behind_proxy(headers: &mut HeaderMap) {
    use axum::http::{header, HeaderValue};
    let cookies: Vec<HeaderValue> = headers.get_all(header::SET_COOKIE).iter().cloned().collect();
    if !cookies.is_empty() {
        headers.remove(header::SET_COOKIE);
        for cookie in cookies {
            let text = cookie.to_str().unwrap_or_default();
            let secured = if text.starts_with(hexdb_core::SESSION_COOKIE) && !text.to_ascii_lowercase().contains("; secure") {
                HeaderValue::from_str(&format!("{}; Secure", text)).unwrap_or(cookie)
            } else {
                cookie
            };
            headers.append(header::SET_COOKIE, secured);
        }
    }
    headers.entry(header::STRICT_TRANSPORT_SECURITY).or_insert(HeaderValue::from_static("max-age=31536000"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_is_believed_only_from_trusted_proxies() {
        let proxies = TrustedProxies::parse(&["10.0.0.0/8".into()]).unwrap();
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        assert!(proxies.says_https("10.1.2.3".parse().unwrap(), &h));
        assert!(!proxies.says_https("203.0.113.9".parse().unwrap(), &h), "a client can't claim HTTPS");
        h.insert("x-forwarded-proto", "https, http".parse().unwrap());
        assert!(!proxies.says_https("10.1.2.3".parse().unwrap(), &h), "the nearest hop decides");

        let mut response = HeaderMap::new();
        response.append(axum::http::header::SET_COOKIE, format!("{}=abc; Path=/; HttpOnly", hexdb_core::SESSION_COOKIE).parse().unwrap());
        response.append(axum::http::header::SET_COOKIE, "other=1".parse().unwrap());
        secure_behind_proxy(&mut response);
        let cookies: Vec<_> = response.get_all(axum::http::header::SET_COOKIE).iter().map(|v| v.to_str().unwrap().to_string()).collect();
        assert!(cookies[0].ends_with("; Secure"), "{:?}", cookies);
        assert_eq!(cookies[1], "other=1");
        assert!(response.contains_key(axum::http::header::STRICT_TRANSPORT_SECURITY));
    }

    fn headers(xff: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", xff.parse().unwrap());
        h
    }

    #[test]
    fn ranges_match() {
        let c = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(c.contains("10.200.1.1".parse().unwrap()));
        assert!(!c.contains("11.0.0.1".parse().unwrap()));
        assert!(c.contains("::ffff:10.1.2.3".parse().unwrap()), "IPv4-mapped IPv6");
        assert!(Cidr::parse("fd00::/8").unwrap().contains("fd12::1".parse().unwrap()));
        assert!(Cidr::parse("127.0.0.1").unwrap().contains("127.0.0.1".parse().unwrap()));
        assert!(Cidr::parse("10.0.0.0/33").is_none());
        assert!(Cidr::parse("proxy.local").is_none());
        assert!(TrustedProxies::parse(&["nope".into()]).is_err());
    }

    #[test]
    fn forwarded_for_is_only_believed_from_trusted_proxies() {
        let proxies = TrustedProxies::parse(&["10.0.0.0/8".into()]).unwrap();
        let proxy: IpAddr = "10.0.0.5".parse().unwrap();
        let stranger: IpAddr = "203.0.113.9".parse().unwrap();
        // From the proxy: the rightmost untrusted hop is the client.
        assert_eq!(proxies.resolve(proxy, &headers("198.51.100.7")), "198.51.100.7".parse::<IpAddr>().unwrap());
        assert_eq!(proxies.resolve(proxy, &headers("1.1.1.1, 198.51.100.7, 10.0.0.9")), "198.51.100.7".parse::<IpAddr>().unwrap(), "a spoofed leftmost entry is ignored");
        assert_eq!(proxies.resolve(proxy, &HeaderMap::new()), proxy);
        assert_eq!(proxies.resolve(proxy, &headers("garbage")), proxy);
        // From anyone else: the header is ignored.
        assert_eq!(proxies.resolve(stranger, &headers("1.2.3.4")), stranger);
        assert_eq!(TrustedProxies::default().resolve(proxy, &headers("1.2.3.4")), proxy);
    }

    #[test]
    fn fly_proxy_header_is_parsed_as_the_original_client() {
        let mut h = HeaderMap::new();
        h.insert("fly-client-ip", "198.51.100.7".parse().unwrap());
        assert_eq!(fly_client_ip(&h), Some("198.51.100.7".parse().unwrap()));
        h.insert("fly-client-ip", "not an address".parse().unwrap());
        assert_eq!(fly_client_ip(&h), None);
    }
}
