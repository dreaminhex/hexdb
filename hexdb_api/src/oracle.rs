// HexDB API: the Oracle, the lattice's AI hex
//
// A hex with `identity.role = "oracle"` never leads and keeps no user data
// (only the system tessellations: users, roles, configuration). While one is
// live, the other hexes pass it every AI question: MCP (`/mcp`), the chat
// (`/ai/chat`) and A2A (`/a2a`, and its tasks). It runs the model and the
// tool-use loop there, so the waiting on the AI provider and the chat's
// per-user and per-address limits stay off the hexes that hold the data.
//
// Each lookup the model asks for (`crate::agent`'s tools) goes to a hex that
// holds every slice, preferring a replica to the Overseer: a signed
// `POST /lattice/ai-tool` naming the user, which that hex runs as the user
// (their permissions, row filters and field masks, as they stand there), and
// answers with the result. The Oracle cuts results to size as before.
//
// Reading from an external MCP server is the exception: only partition zero's Overseer
// opens those credentials and makes those calls. The question goes there with the
// request (`POST /lattice/mcp-read`), so that hex can check the arguments against it, and
// only the operation's own fields come back.
//
// Without a live Oracle every hex answers AI questions itself, as before: an
// Oracle takes load off the lattice, and AI doesn't stop when it does.

use crate::handlers::{ApiError, ApiResult, Engine};
use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::IntoResponse,
    Json,
};
use hexdb_core::mcp_client::read::{McpEvidence, McpRead};
use hexdb_core::{
    engine::HexDBEngine,
    network::discovery::{PeerHex, ROLE_ORACLE, ROLE_OVERSEER},
    Principal,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tracing::warn;

/// The lattice route the Oracle runs tools through.
pub const TOOL_PATH: &str = "/lattice/ai-tool";
/// Longest a tool may take on the hex that runs it.
const TOOL_TIMEOUT: Duration = Duration::from_secs(60);

/// The lattice route to external MCP servers.
pub const MCP_PATH: &str = "/lattice/mcp-read";
/// Room for a 20,000-character question even with six-byte JSON escapes, plus one argument.
pub const MCP_BODY_LIMIT: usize = 128 * 1024;
/// A read is bounded to 10 seconds on the Overseer; this leaves room to record it.
const MCP_TIMEOUT: Duration = Duration::from_secs(20);

/// Read from an external MCP server for a question: here, or on the hex that may. Asked
/// once: a read that gets no answer may have been made.
pub async fn external_read(engine: &HexDBEngine, principal: &Principal, connection_id: &str, provider: &str, read: &McpRead) -> McpEvidence {
    if engine.makes_mcp_calls() {
        return read_for_question(engine, principal, connection_id, provider, read).await;
    }
    let body = json!({ "user_id": principal.user_id, "connection_id": connection_id, "provider": provider, "read": read });
    match hexdb_core::replication::post_to_overseer_for(engine, MCP_PATH, &body, MCP_TIMEOUT).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| McpEvidence::failed(provider, &read.operation, "mcp_unavailable", "The Overseer's answer was unreadable.")),
        Err(e) => {
            warn!("⚠️ The Overseer couldn't make an MCP read: {:#}", e);
            McpEvidence::failed(provider, &read.operation, "mcp_unavailable", "The hex that makes these calls can't be reached right now.")
        }
    }
}

/// The read itself, with refusals as evidence too: a question goes on without it.
async fn read_for_question(engine: &HexDBEngine, principal: &Principal, connection_id: &str, provider: &str, read: &McpRead) -> McpEvidence {
    if !engine.may_use_mcp_in_tess(principal) {
        return McpEvidence::failed(provider, &read.operation, "mcp_not_allowed", "External connections aren't available to this user.");
    }
    engine.read_mcp(connection_id, read, principal, "ai.chat.mcp_read").await.unwrap_or_else(|e| {
        let (code, message) = match e.downcast_ref::<hexdb_core::EngineError>() {
            Some(_) => ("mcp_not_allowed", "The connection isn't available to this user, or is off."),
            None => {
                warn!("⚠️ An MCP read failed: {:#}", e);
                ("mcp_unavailable", "The read failed; see the server log.")
            }
        };
        McpEvidence::failed(provider, &read.operation, code, message)
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ForwardedRead {
    user_id: String,
    connection_id: String,
    provider: String,
    #[serde(deserialize_with = "read_object")]
    read: ReadFields,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFields {
    operation: String,
    question: String,
    #[serde(deserialize_with = "one_argument")]
    input: Value,
}

// Derived struct decoders also accept positional arrays. This protocol requires
// named fields at both levels so each field is checked and duplicates are errors.
fn read_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an MCP request object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    deserializer.deserialize_map(Object(std::marker::PhantomData))
}

// Every approved operation takes one string argument. Read exactly that shape
// before constructing a Value, including for administrator-reviewed custom tools.
fn one_argument<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Value, D::Error> {
    struct Argument;
    impl<'de> serde::de::Visitor<'de> for Argument {
        type Value = Value;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("one string argument")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            use serde::de::Error;
            let (name, value) = map.next_entry::<String, String>()?.ok_or_else(|| A::Error::custom("missing argument"))?;
            if name.is_empty() || name.len() > 64 || value.len() > 4096 || map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                return Err(A::Error::custom("invalid argument"));
            }
            Ok(json!({ (name): value }))
        }
    }
    deserializer.deserialize_map(Argument)
}

fn parse_forwarded_read(body: &[u8]) -> Result<ForwardedRead, ApiError> {
    let invalid = || ApiError::invalid("Invalid MCP read.");
    if body.is_empty() || body.len() > MCP_BODY_LIMIT {
        return Err(invalid());
    }
    let mut decoder = serde_json::Deserializer::from_slice(body);
    let request: ForwardedRead = read_object(&mut decoder).map_err(|_| invalid())?;
    decoder.end().map_err(|_| invalid())?;
    let identifier = |s: &str| (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
    if ulid::Ulid::from_string(&request.user_id).is_err()
        || !identifier(&request.connection_id)
        || !identifier(&request.provider)
        || !identifier(&request.read.operation)
        || request.read.question.trim().is_empty()
        || request.read.question.chars().count() > 20_000
    {
        return Err(invalid());
    }
    Ok(request)
}

/// `POST /lattice/mcp-read`: an external read for the hex answering a question, as the user it names.
pub async fn mcp_read(method: Method, uri: Uri, headers: HeaderMap, axum::extract::State(engine): Engine, body: Bytes) -> ApiResult {
    crate::lattice::authorize(&engine, &headers, &method, &uri, &body)?;
    if !engine.makes_mcp_calls() {
        return Err(ApiError::new(StatusCode::MISDIRECTED_REQUEST, "not_overseer", "Only partition zero's Overseer makes MCP calls."));
    }
    let request = parse_forwarded_read(&body)?;
    let ReadFields { operation, input, question } = request.read;
    let read = McpRead { operation, input, question };
    // The user as they stand on this hex: their current roles; refused if locked or gone.
    let evidence = match hexdb_core::users::principal_for(&engine, &request.user_id, "oracle").await {
        Ok(principal) => read_for_question(&engine, &principal, &request.connection_id, &request.provider, &read).await,
        Err(_) => McpEvidence::failed(&request.provider, &read.operation, "mcp_not_allowed", "The user is locked or gone."),
    };
    Ok(Json(evidence).into_response())
}

/// True for the requests an Oracle answers: AI questions.
pub fn is_ai_question(method: &Method, path: &str) -> bool {
    (path == "/mcp" && method == Method::POST) || path == "/ai/chat" || path == "/a2a" || path.starts_with("/a2a/")
}

/// A live Oracle, if the lattice has one (the same one from every hex while the view agrees).
pub async fn live_oracle(engine: &HexDBEngine) -> Option<PeerHex> {
    let me = engine.id.to_string();
    let peers = engine.peers.lock().await;
    peers.iter().filter(|p| p.status == "active" && p.hex.role == ROLE_ORACLE && p.hex.id != me).map(|p| p.hex.clone()).min_by(|a, b| a.id.cmp(&b.id))
}

/// Hexes that can run a tool (they hold every slice), replicas first so the
/// Overseer takes the fewest; spread across the replicas in turn.
async fn data_hexes(engine: &HexDBEngine) -> Vec<PeerHex> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let peers = engine.peers.lock().await;
    let mut replicas: Vec<PeerHex> = peers
        .iter()
        .filter(|p| p.status == "active" && p.hex.role != ROLE_ORACLE && p.hex.role != ROLE_OVERSEER && p.hex.slices_held == hexdb_core::slicing::ALL_SLICES)
        .map(|p| p.hex.clone())
        .collect();
    replicas.sort_by(|a, b| a.id.cmp(&b.id));
    if !replicas.is_empty() {
        let turn = NEXT.fetch_add(1, Ordering::Relaxed) % replicas.len();
        replicas.rotate_left(turn);
    }
    replicas.extend(peers.iter().filter(|p| p.status == "active" && p.hex.role == ROLE_OVERSEER).map(|p| p.hex.clone()));
    replicas
}

/// Run a tool for `principal` on a hex that holds the data (the Oracle has none).
pub async fn remote_tool(engine: &HexDBEngine, principal: &Principal, name: &str, input: &Value) -> Result<Value, String> {
    let hexes = data_hexes(engine).await;
    if hexes.is_empty() {
        return Err("No hex holding the lattice's data is reachable right now; try again shortly.".into());
    }
    let body = json!({ "user_id": principal.user_id, "tool": name, "input": input });
    let mut last = String::new();
    // A second hex only when the first couldn't be reached or answer.
    for hex in hexes.iter().take(2) {
        match hexdb_core::replication::post_to_peer_for(engine, hex, TOOL_PATH, &body, TOOL_TIMEOUT).await {
            Ok(bytes) => {
                let answer: Value = serde_json::from_slice(&bytes).map_err(|e| format!("'{}' answered unreadably: {}", hex.name, e))?;
                return match answer.get("error").and_then(Value::as_str) {
                    Some(error) => Err(error.to_string()),
                    None => Ok(answer.get("result").cloned().unwrap_or(Value::Null)),
                };
            }
            Err(e) => {
                warn!("⚠️ The Oracle couldn't run '{}' on '{}': {:#}", name, hex.name, e);
                last = format!("{:#}", e);
            }
        }
    }
    Err(format!("The hexes holding the data couldn't answer ({}); try again shortly.", last))
}

/// `POST /lattice/ai-tool`: run a tool for the Oracle, as the user it names.
pub async fn ai_tool(method: Method, uri: Uri, headers: HeaderMap, axum::extract::State(engine): Engine, body: Bytes) -> ApiResult {
    crate::lattice::authorize(&engine, &headers, &method, &uri, &body)?;
    if engine.is_oracle() || engine.is_partial_replica() {
        return Err(ApiError::new(StatusCode::MISDIRECTED_REQUEST, "no_data", "This hex doesn't hold every slice, so it can't run tools for the Oracle."));
    }
    let request: Value = serde_json::from_slice(&body).map_err(|e| ApiError::invalid(e.to_string()))?;
    let field = |k: &str| request[k].as_str().ok_or_else(|| ApiError::invalid(format!("{} is required.", k)));
    let (user_id, tool) = (field("user_id")?, field("tool")?);
    // The user as they stand on this hex: their current roles; refused if locked or gone.
    let principal = match hexdb_core::users::principal_for(&engine, user_id, "oracle").await {
        Ok(principal) => principal,
        Err(e) => return Ok(Json(json!({ "error": format!("{:#}", e) })).into_response()),
    };
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    let answer = match crate::agent::run_tool_as(&engine, &principal, tool, &input).await {
        Ok(result) => json!({ "result": result }),
        Err(error) => json!({ "error": error }),
    };
    Ok(Json(answer).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forwarded() -> Value {
        let read = McpRead {
            operation: "confluence.page".into(),
            input: json!({"page":"65958"}),
            question: "What's on page 65958?".into(),
        };
        json!({"user_id":ulid::Ulid::generate().to_string(),"connection_id":"docs-2","provider":"atlassian","read":read})
    }

    #[test]
    fn forwarded_mcp_reads_accept_the_wire_format_and_bound_the_body() {
        let mut request = forwarded();
        let parse = |value: &Value| parse_forwarded_read(&serde_json::to_vec(value).unwrap());
        let parsed = parse(&request).unwrap();
        assert_eq!(parsed.read.input, request["read"]["input"]);
        request["read"]["question"] = json!("文".repeat(20_000));
        assert!(parse(&request).is_ok());
        request["read"]["question"] = json!("a".repeat(20_001));
        assert!(parse(&request).is_err());
        let mut bytes = serde_json::to_vec(&forwarded()).unwrap();
        bytes.resize(MCP_BODY_LIMIT, b' ');
        assert!(parse_forwarded_read(&bytes).is_ok());
        bytes.push(b' ');
        assert!(parse_forwarded_read(&bytes).is_err());
    }

    #[test]
    fn forwarded_mcp_reads_require_one_named_request_and_one_named_read() {
        let mut request = forwarded();
        let positional = json!([request["user_id"], request["connection_id"], request["provider"], request["read"]]);
        assert!(parse_forwarded_read(&serde_json::to_vec(&positional).unwrap()).is_err());
        let trailing = format!("{request} {request}");
        assert!(parse_forwarded_read(trailing.as_bytes()).is_err());
        let read = &request["read"];
        request["read"] = json!([read["operation"], read["question"], read["input"]]);
        assert!(parse_forwarded_read(&serde_json::to_vec(&request).unwrap()).is_err());
    }

    #[test]
    fn forwarded_mcp_reads_reject_extra_fields_and_non_scalar_or_duplicate_arguments() {
        let original = forwarded();
        for (pointer, bad) in [
            ("/user_id", json!("invalid")),
            ("/connection_id", json!("")),
            ("/provider", json!("a".repeat(65))),
            ("/read/operation", json!("not an operation")),
            ("/read/question", json!(" ")),
            ("/read/input", json!({})),
            ("/read/input", json!({"page":"65958","another":"value"})),
            ("/read/input/page", json!({"nested":true})),
            ("/read/input/page", json!("a".repeat(4097))),
        ] {
            let mut changed = original.clone();
            *changed.pointer_mut(pointer).unwrap() = bad;
            assert!(parse_forwarded_read(&serde_json::to_vec(&changed).unwrap()).is_err(), "{pointer}");
        }
        for pointer in ["", "/read"] {
            let mut changed = original.clone();
            changed.pointer_mut(pointer).unwrap()["extra"] = json!(true);
            assert!(parse_forwarded_read(&serde_json::to_vec(&changed).unwrap()).is_err());
        }
        let duplicate = original.to_string().replace(r#""page":"65958""#, r#""page":"65958","page":"65958""#);
        assert!(parse_forwarded_read(duplicate.as_bytes()).is_err());
    }
}
