// HexDB lattice authentication
//
// Hexes prove to each other that they hold the lattice key
// (`HexConfig::lattice_key`) without ever sending it:
//
//   Discovery (TCP):
//     prober    -> HEXDB_HELLO2 <unix seconds> <nonce> <mac("hello", ts, nonce)>
//     responder -> HEXDB_IDENTITY <json> <mac("identity", nonce, json)>
//   A responder answers only a valid, fresh (±60 s), never-seen hello, so
//   strangers learn nothing; the prober accepts only an identity bound to its
//   own nonce, so a replayed or forged reply can't impersonate an Overseer.
//
//   Replication (HTTP): every request to /lattice/* carries
//     X-HexDB-Lattice-Signature: <unix seconds>.<nonce>.<mac("request", ts, nonce, METHOD, path?query, body hash)>
//   checked for freshness (±60 s) and single use.
//
// MACs are keyed BLAKE3 with keys derived from the lattice key, compared in
// constant time.
//
// Data that must stay secret on the wire even without TLS (file chunks, the
// content key) is sealed with AES-256-GCM under a transfer key derived from
// the lattice key (`seal` / `open`).
//
// Rotation: a hex can hold previous lattice keys (`previous_lattice_secrets`).
// It signs with the current key and accepts any of them, answering a hello
// with the key the hello used. A hex whose signed request or hello isn't
// accepted retries with its previous keys, so hexes can be moved to a new
// secret one at a time.

use crate::crypt::random_bytes;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const LATTICE_SIGNATURE_HEADER: &str = "x-hexdb-lattice-signature";
/// A lattice route's answer to a signed request: `mac("response", the request's
/// signature header, status, body hash)`, so a replica knows the data came from
/// a hex holding the lattice key, for that request (it can't be replayed onto another).
pub const LATTICE_RESPONSE_HEADER: &str = "x-hexdb-lattice-response";
const MAX_SKEW_SECONDS: i64 = 60;

fn mac(key: &[u8; 32], parts: &[&[u8]]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new_keyed(key);
    for part in parts {
        // Length-prefix each part so boundaries can't be shifted.
        hasher.update(&(part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher.finalize()
}

fn parse_mac(hex: &str) -> Option<blake3::Hash> {
    blake3::Hash::from_hex(hex).ok()
}

fn fresh(ts: i64) -> bool {
    (jiff::Timestamp::now().as_second() - ts).abs() <= MAX_SKEW_SECONDS
}

fn new_nonce() -> String {
    hex::encode(random_bytes(16))
}

/// Single-use nonces seen within the freshness window.
#[derive(Default)]
pub struct NonceCache {
    seen: Mutex<HashMap<String, Instant>>,
}

impl NonceCache {
    /// True the first time a nonce is seen (within the window).
    pub fn first_use(&self, nonce: &str) -> bool {
        let now = Instant::now();
        let window = Duration::from_secs((MAX_SKEW_SECONDS * 2) as u64);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() > 10_000 {
            seen.retain(|_, at| now.duration_since(*at) < window);
        }
        if seen.get(nonce).is_some_and(|at| now.duration_since(*at) < window) {
            return false;
        }
        seen.insert(nonce.to_string(), now);
        true
    }
}

/// Keys derived from one lattice key.
#[derive(Clone)]
struct KeySet {
    discovery: [u8; 32],
    requests: [u8; 32],
    transfer: [u8; 32],
}

impl KeySet {
    fn new(lattice_key: &[u8; 32]) -> Self {
        KeySet {
            discovery: blake3::derive_key("HexDB 2026 discovery handshake v1", lattice_key),
            requests: blake3::derive_key("HexDB 2026 replication request v1", lattice_key),
            transfer: blake3::derive_key("HexDB 2026 lattice transfer v1", lattice_key),
        }
    }
}

/// Keys derived from the lattice key and any previous lattice keys (current first).
#[derive(Clone)]
pub struct LatticeKeys {
    sets: std::sync::Arc<Vec<KeySet>>,
}

impl LatticeKeys {
    pub fn new(lattice_key: &[u8; 32]) -> Self {
        Self::with_previous(std::slice::from_ref(lattice_key))
    }

    /// The current key first, then previous ones. Panics if `keys` is empty.
    pub fn with_previous(keys: &[[u8; 32]]) -> Self {
        assert!(!keys.is_empty(), "at least the current lattice key");
        LatticeKeys { sets: std::sync::Arc::new(keys.iter().map(KeySet::new).collect()) }
    }

    /// How many keys are held (1 + previous keys).
    pub fn len(&self) -> usize {
        self.sets.len()
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    // --- discovery -----------------------------------------------------------

    /// A hello line (without the newline) with the current key, and the nonce to expect in the reply.
    pub fn hello(&self) -> (String, String) {
        self.hello_with(0)
    }

    /// A hello signed with key `index` (0 is the current key).
    pub fn hello_with(&self, index: usize) -> (String, String) {
        let ts = jiff::Timestamp::now().as_second();
        let nonce = new_nonce();
        let tag = mac(&self.sets[index].discovery, &[b"hello", ts.to_string().as_bytes(), nonce.as_bytes()]);
        (format!("HEXDB_HELLO2 {} {} {}", ts, nonce, tag.to_hex()), nonce)
    }

    /// Check a hello line; returns its nonce and the index of the key it used,
    /// if valid, fresh, and unused.
    pub fn check_hello(&self, line: &str, seen: &NonceCache) -> Option<(String, usize)> {
        let mut parts = line.trim().split(' ');
        if parts.next()? != "HEXDB_HELLO2" {
            return None;
        }
        let ts_text = parts.next()?;
        let nonce = parts.next()?;
        let tag = parse_mac(parts.next()?)?;
        if parts.next().is_some() || nonce.len() != 32 {
            return None;
        }
        let ts: i64 = ts_text.parse().ok()?;
        if !fresh(ts) {
            return None;
        }
        let index = self.sets.iter().position(|s| mac(&s.discovery, &[b"hello", ts_text.as_bytes(), nonce.as_bytes()]) == tag)?;
        seen.first_use(nonce).then(|| (nonce.to_string(), index))
    }

    /// The identity reply line for a hello's nonce, with the key the hello used.
    pub fn identity_reply(&self, index: usize, nonce: &str, json: &str) -> String {
        let tag = mac(&self.sets[index].discovery, &[b"identity", nonce.as_bytes(), json.as_bytes()]);
        format!("HEXDB_IDENTITY {} {}", json, tag.to_hex())
    }

    /// The line a prober sends after a genuine identity reply: its own
    /// discovery address, so the hex it probed can probe it back.
    pub fn seen_line(&self, index: usize, nonce: &str, addr: &str) -> String {
        let tag = mac(&self.sets[index].discovery, &[b"seen", nonce.as_bytes(), addr.as_bytes()]);
        format!("HEXDB_SEEN {} {}", addr, tag.to_hex())
    }

    /// Check a prober's `seen_line` for the hello's nonce; returns its address if genuine.
    pub fn check_seen<'a>(&self, index: usize, nonce: &str, line: &'a str) -> Option<&'a str> {
        let rest = line.trim_end().strip_prefix("HEXDB_SEEN ")?;
        let (addr, tag) = rest.rsplit_once(' ')?;
        let tag = parse_mac(tag)?;
        (!addr.is_empty() && !addr.contains(' ') && mac(&self.sets[index].discovery, &[b"seen", nonce.as_bytes(), addr.as_bytes()]) == tag).then_some(addr)
    }

    /// Check an identity reply to a hello sent with key `index`; returns the JSON if genuine.
    pub fn check_identity<'a>(&self, index: usize, nonce: &str, line: &'a str) -> Option<&'a str> {
        let rest = line.trim_end().strip_prefix("HEXDB_IDENTITY ")?;
        let (json, tag) = rest.rsplit_once(' ')?;
        let tag = parse_mac(tag)?;
        (mac(&self.sets[index].discovery, &[b"identity", nonce.as_bytes(), json.as_bytes()]) == tag).then_some(json)
    }

    // --- replication requests -------------------------------------------------

    /// The signature header value for a request, with the current key.
    pub fn sign_request(&self, method: &str, path_and_query: &str, body: &[u8]) -> String {
        self.sign_request_with(0, method, path_and_query, body)
    }

    /// The signature header value for a request, with key `index`.
    pub fn sign_request_with(&self, index: usize, method: &str, path_and_query: &str, body: &[u8]) -> String {
        let ts = jiff::Timestamp::now().as_second();
        let nonce = new_nonce();
        let body_hash = blake3::hash(body);
        let tag = mac(
            &self.sets[index].requests,
            &[b"request", ts.to_string().as_bytes(), nonce.as_bytes(), method.as_bytes(), path_and_query.as_bytes(), body_hash.as_bytes()],
        );
        format!("{}.{}.{}", ts, nonce, tag.to_hex())
    }

    /// The response signature for a signed request's answer (with the current key).
    pub fn sign_response(&self, request_signature: &str, status: u16, body: &[u8]) -> String {
        let body_hash = blake3::hash(body);
        mac(&self.sets[0].requests, &[b"response", request_signature.as_bytes(), status.to_string().as_bytes(), body_hash.as_bytes()]).to_hex().to_string()
    }

    /// Check a response signature made with any held key.
    pub fn verify_response(&self, request_signature: &str, status: u16, body: &[u8], tag: &str) -> bool {
        let Some(tag) = parse_mac(tag) else { return false };
        let body_hash = blake3::hash(body);
        self.sets
            .iter()
            .any(|s| mac(&s.requests, &[b"response", request_signature.as_bytes(), status.to_string().as_bytes(), body_hash.as_bytes()]) == tag)
    }

    // --- sealed data ------------------------------------------------------------

    /// Encrypt data for another hex with the current transfer key:
    /// `nonce || AES-256-GCM(data)`, with `aad` authenticated.
    pub fn seal(&self, data: &[u8], aad: &[u8]) -> Vec<u8> {
        use aes_gcm::aead::{Aead, KeyInit, Payload};
        let cipher = aes_gcm::Aes256Gcm::new(&aes_gcm::Key::<aes_gcm::Aes256Gcm>::from(self.sets[0].transfer));
        let nonce = crate::crypt::random_bytes(crate::crypt::NONCE_LEN);
        let sealed = cipher.encrypt(&aes_gcm::Nonce::try_from(&nonce[..]).expect("NONCE_LEN bytes"), Payload { msg: data, aad }).expect("AES-GCM encryption of a bounded message");
        [nonce, sealed].concat()
    }

    /// A keyed fingerprint of a secret (16 hex digits): the same value gives
    /// the same fingerprint in the lattice, and it reveals nothing about the value.
    pub fn fingerprint(&self, data: &[u8]) -> String {
        let key = blake3::derive_key("HexDB 2026 config fingerprint v1", &self.sets[0].transfer);
        blake3::keyed_hash(&key, data).to_hex()[..16].to_string()
    }

    /// A tag over a record HexDB wrote itself (an imported document's provenance), so a
    /// copy anyone else wrote can be told apart. Made with the current key.
    pub fn sign_record(&self, data: &[u8]) -> String {
        Self::record_tag(&self.sets[0], data)
    }

    /// Whether a record's tag was made by any of these keys (so it survives a rotation).
    pub fn verify_record(&self, data: &[u8], tag: &str) -> bool {
        self.sets.iter().any(|set| {
            let expected = Self::record_tag(set, data);
            expected.len() == tag.len() && expected.bytes().zip(tag.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
        })
    }

    fn record_tag(set: &KeySet, data: &[u8]) -> String {
        let key = blake3::derive_key("HexDB 2026 imported record v1", &set.transfer);
        blake3::keyed_hash(&key, data).to_hex().to_string()
    }

    /// Decrypt data sealed by a hex holding any of these keys.
    pub fn open(&self, sealed: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
        use aes_gcm::aead::{Aead, KeyInit, Payload};
        if sealed.len() < crate::crypt::NONCE_LEN {
            return None;
        }
        let (nonce, body) = sealed.split_at(crate::crypt::NONCE_LEN);
        self.sets.iter().find_map(|set| {
            let cipher = aes_gcm::Aes256Gcm::new(&aes_gcm::Key::<aes_gcm::Aes256Gcm>::from(set.transfer));
            cipher.decrypt(&aes_gcm::Nonce::try_from(nonce).expect("split at NONCE_LEN"), Payload { msg: body, aad }).ok()
        })
    }

    /// Verify a request signature made with any held key (fresh, single use,
    /// and matching this request).
    pub fn verify_request(&self, header: &str, method: &str, path_and_query: &str, body: &[u8], seen: &NonceCache) -> bool {
        let mut parts = header.trim().split('.');
        let (Some(ts_text), Some(nonce), Some(tag), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return false;
        };
        let (Ok(ts), Some(tag)) = (ts_text.parse::<i64>(), parse_mac(tag)) else { return false };
        if !fresh(ts) || nonce.len() != 32 {
            return false;
        }
        let body_hash = blake3::hash(body);
        let matched = self.sets.iter().any(|s| {
            mac(
                &s.requests,
                &[b"request", ts_text.as_bytes(), nonce.as_bytes(), method.as_bytes(), path_and_query.as_bytes(), body_hash.as_bytes()],
            ) == tag
        });
        matched && seen.first_use(nonce)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_are_bound_to_their_request() {
        let keys = LatticeKeys::new(&[1u8; 32]);
        let stranger = LatticeKeys::new(&[2u8; 32]);
        let request = keys.sign_request("GET", "/lattice/changes?after=1", b"");
        let other = keys.sign_request("GET", "/lattice/changes?after=1", b"");
        let tag = keys.sign_response(&request, 200, b"{\"changes\":[]}");
        assert!(keys.verify_response(&request, 200, b"{\"changes\":[]}", &tag));
        assert!(!keys.verify_response(&request, 200, b"{\"changes\":[1]}", &tag), "a changed body");
        assert!(!keys.verify_response(&request, 404, b"{\"changes\":[]}", &tag), "a changed status");
        assert!(!keys.verify_response(&other, 200, b"{\"changes\":[]}", &tag), "replayed onto another request");
        assert!(!stranger.verify_response(&request, 200, b"{\"changes\":[]}", &tag), "another lattice's key");
        let rotated = LatticeKeys::with_previous(&[[3u8; 32], [1u8; 32]]);
        assert!(rotated.verify_response(&request, 200, b"{\"changes\":[]}", &tag), "a previous key still verifies");
    }

    #[test]
    fn discovery_handshake_is_mutual_and_single_use() {
        let keys = LatticeKeys::new(&[1u8; 32]);
        let stranger = LatticeKeys::new(&[2u8; 32]);
        let seen = NonceCache::default();

        let (hello, nonce) = keys.hello();
        assert!(stranger.check_hello(&hello, &NonceCache::default()).is_none(), "wrong key");
        assert_eq!(keys.check_hello(&hello, &seen), Some((nonce.clone(), 0)));
        assert!(keys.check_hello(&hello, &seen).is_none(), "replayed hello");
        assert!(keys.check_hello("HEXDB_HELLO", &seen).is_none(), "old unauthenticated hello");

        let reply = keys.identity_reply(0, &nonce, r#"{"id":"a"}"#);
        assert_eq!(keys.check_identity(0, &nonce, &reply), Some(r#"{"id":"a"}"#));
        assert!(keys.check_identity(0, "another-nonce-0000000000000000000", &reply).is_none(), "bound to the nonce");
        assert!(stranger.check_identity(0, &nonce, &reply).is_none());
        let forged = reply.replace(r#""a""#, r#""b""#);
        assert!(keys.check_identity(0, &nonce, &forged).is_none(), "tampered JSON");
    }

    #[test]
    fn previous_keys_are_accepted_during_a_rotation() {
        let (old, new) = ([1u8; 32], [2u8; 32]);
        let rotated = LatticeKeys::with_previous(&[new, old]);
        let legacy = LatticeKeys::new(&old);
        let seen = NonceCache::default();

        // A hex still on the old key is answered with the old key.
        let (hello, nonce) = legacy.hello();
        let (_, index) = rotated.check_hello(&hello, &seen).unwrap();
        assert_eq!(index, 1);
        let reply = rotated.identity_reply(index, &nonce, "{}");
        assert_eq!(legacy.check_identity(0, &nonce, &reply), Some("{}"));

        // The rotated hex probes an old hex with its previous key.
        let (hello, nonce) = rotated.hello_with(1);
        let (_, index) = legacy.check_hello(&hello, &seen).unwrap();
        assert_eq!(rotated.check_identity(1, &nonce, &legacy.identity_reply(index, &nonce, "{}")), Some("{}"));

        // Requests: either key verifies on the rotated hex; the old hex needs the old key.
        assert!(rotated.verify_request(&legacy.sign_request("GET", "/x", b""), "GET", "/x", b"", &seen));
        assert!(!legacy.verify_request(&rotated.sign_request("GET", "/x", b""), "GET", "/x", b"", &seen));
        assert!(legacy.verify_request(&rotated.sign_request_with(1, "GET", "/x", b""), "GET", "/x", b"", &seen));
    }

    #[test]
    fn request_signatures_bind_the_request() {
        let keys = LatticeKeys::new(&[1u8; 32]);
        let seen = NonceCache::default();
        let sig = keys.sign_request("GET", "/lattice/changes?after=5", b"");
        assert!(!LatticeKeys::new(&[2u8; 32]).verify_request(&sig, "GET", "/lattice/changes?after=5", b"", &NonceCache::default()));
        assert!(!keys.verify_request(&sig, "GET", "/lattice/changes?after=0", b"", &NonceCache::default()), "other path");
        assert!(!keys.verify_request(&sig, "POST", "/lattice/changes?after=5", b"", &NonceCache::default()), "other method");
        assert!(keys.verify_request(&sig, "GET", "/lattice/changes?after=5", b"", &seen));
        assert!(!keys.verify_request(&sig, "GET", "/lattice/changes?after=5", b"", &seen), "replay");

        let body_sig = keys.sign_request("POST", "/lattice/revoke", b"{\"a\":1}");
        assert!(!keys.verify_request(&body_sig, "POST", "/lattice/revoke", b"{\"a\":2}", &NonceCache::default()), "other body");

        let old = format!("{}.{}.{}", jiff::Timestamp::now().as_second() - 600, "0".repeat(32), "0".repeat(64));
        assert!(!keys.verify_request(&old, "GET", "/x", b"", &NonceCache::default()));
        assert!(!keys.verify_request("garbage", "GET", "/x", b"", &NonceCache::default()));
    }
}
