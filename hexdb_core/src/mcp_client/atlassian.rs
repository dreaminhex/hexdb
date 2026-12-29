//! One approved site and cloud. Individual grants are independent of board and
//! space grants. A credential never sets scope.
use super::transport::{check_destination, Failure, Limits};
use super::Tool;
use crate::egress;
use reqwest::Url;
use serde_json::{json, Map, Value};

pub(super) const BOARD: &str = "getJiraBoardIssueData";
pub(super) const SPACE: &str = "listConfluenceContent";
pub(super) const RESOLVE: &str = "getConfluenceSpace";
pub(super) const DISPATCH: &str = "executeRead";
pub(super) const ISSUE: &str = "getJiraIssue";
pub(super) const PAGE: &str = "getConfluenceContent";

pub(super) const DEMO_ISSUE: &str = "KAN-7";
pub(super) const DEMO_PAGE: &str = "425985";
const DEMO_SPACE: &str = "294916";
const DEMO_CLOUD: &str = "f4e70953-9c71-44c4-a22f-44596c690863";
const DEMO_SITE: &str = "hexdb.atlassian.net";
const STEPS: [&str; 2] = ["Check the confirmation queue depth", "Verify the payment processor status"];

fn number(s: &str) -> bool {
    (1..=20).contains(&s.len()) && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
}

fn issue_key(s: &str) -> bool {
    s.split_once('-').is_some_and(|(project, n)| {
        (2..=32).contains(&project.len())
            && project.as_bytes()[0].is_ascii_uppercase()
            && project.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && number(n)
    })
}

fn cloud_id(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
            }
        })
}

fn site_name(s: &str) -> bool {
    s.strip_suffix(".atlassian.net").is_some_and(|name| {
        (1..=63).contains(&name.len())
            && !name.starts_with('-')
            && !name.ends_with('-')
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

pub(super) fn valid_resource(s: &str) -> bool {
    match s.split_once(':') {
        Some(("site", site)) => site_name(site),
        Some(("cloud", cloud)) => cloud_id(cloud),
        Some(("board", id)) => number(id) && id.parse::<u32>().is_ok(),
        Some(("space", id)) => {
            number(id)
                || ((1..=64).contains(&id.len())
                    && id.as_bytes()[0].is_ascii_alphabetic()
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        }
        Some(("jira", key)) => issue_key(key),
        Some(("confluence", page)) => number(page) || page.split_once('/').is_some_and(|(space, page)| number(space) && number(page)),
        _ => false,
    }
}

/// The site whose cloud ID is still to be looked up, when that's all that is missing.
pub(super) fn site_without_cloud(resources: &[String]) -> Option<&str> {
    let site = one(resources, "site:").filter(|s| site_name(s))?;
    values(resources, "cloud:").next().is_none().then_some(site)
}

/// Where a site says which cloud it is, without signing in.
pub(super) fn tenant_url(site: &str) -> Option<Url> {
    site_name(site).then(|| Url::parse(&format!("https://{site}/_edge/tenant_info")).ok())?
}

/// Ask a site for its cloud ID. `None` when there's no such site.
pub(super) async fn look_up_cloud(url: &Url, private_networks: bool, limits: &Limits) -> Result<Option<String>, Failure> {
    let work = async {
        let host = url.host_str().unwrap_or_default().to_string();
        let (host, addrs) = check_destination(url, &[host], private_networks).await?;
        let client = egress::pinned_builder(&host, &addrs, limits.total)
            .connect_timeout(limits.connect)
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| Failure::Unavailable("client"))?;
        let mut response = client
            .get(url.clone())
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| if e.is_timeout() { Failure::Timeout } else { Failure::Unavailable("connect") })?;
        match response.status().as_u16() {
            200 => {}
            404 => return Ok(None),
            429 => return Err(Failure::throttled(None)),
            300..=399 => return Err(Failure::Blocked),
            500..=599 => return Err(Failure::Unavailable("server_error")),
            _ => return Err(Failure::InvalidResponse),
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unavailable("interrupted"))? {
            if body.len() + chunk.len() > 4096 {
                return Err(Failure::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        let answer: Value = serde_json::from_slice(&body).map_err(|_| Failure::InvalidResponse)?;
        let id = answer["cloudId"].as_str().filter(|id| cloud_id(id)).ok_or(Failure::InvalidResponse)?;
        Ok(Some(id.to_string()))
    };
    tokio::time::timeout(limits.total, work).await.unwrap_or(Err(Failure::Timeout))
}

fn values<'a>(resources: &'a [String], prefix: &'static str) -> impl Iterator<Item = &'a str> {
    resources.iter().filter_map(move |v| v.strip_prefix(prefix))
}

fn one<'a>(resources: &'a [String], prefix: &'static str) -> Option<&'a str> {
    let mut found = values(resources, prefix);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

pub(super) fn scope(resources: &[String]) -> Option<(&str, &str)> {
    let site = one(resources, "site:")?;
    let cloud = one(resources, "cloud:")?;
    if !resources.iter().all(|s| valid_resource(s)) || (site == DEMO_SITE) != (cloud == DEMO_CLOUD) {
        return None;
    }
    Some((site, cloud))
}

pub(super) fn ids<'a>(tool: &str, resources: &'a [String]) -> Vec<&'a str> {
    if scope(resources).is_none() {
        return vec![];
    }
    match tool {
        BOARD => values(resources, "board:").collect(),
        SPACE => values(resources, "space:").collect(),
        ISSUE => values(resources, "jira:").collect(),
        PAGE => values(resources, "confluence:").map(|s| s.split_once('/').map_or(s, |(_, id)| id)).collect(),
        _ => vec![],
    }
}

/// Construct browser links from the validated site and identifiers, never
/// from a provider's response URLs or free-form text supplied by the model.
pub(super) fn item_url(site: &str, item: &str) -> Option<String> {
    if !site_name(site) {
        return None;
    }
    match item.split_once(':')? {
        ("page", id) if number(id) => Some(format!("https://{site}/wiki/pages/viewpage.action?pageId={id}")),
        ("issue", key) if issue_key(key) => Some(format!("https://{site}/browse/{key}")),
        _ => None,
    }
}

pub(super) fn demo_scope(resources: &[String]) -> bool {
    scope(resources) == Some((DEMO_SITE, DEMO_CLOUD))
        && values(resources, "jira:").any(|key| key == DEMO_ISSUE)
        && values(resources, "confluence:").any(|id| matches!(id, "294916/425985" | DEMO_PAGE))
}

/// Allow only reviewed parameter names. The negotiated schema chooses the
/// spelling, never which values are sent. Reject ambiguous or added requirements.
fn key<'a>(tool: &Tool, aliases: &'a [&'a str]) -> Option<&'a str> {
    let properties = tool.input_schema["properties"].as_object()?;
    let mut names = aliases.iter().copied().filter(|k| properties.contains_key(*k));
    let name = names.next()?;
    (names.next().is_none() && properties[name]["type"] == "string").then_some(name)
}

pub(super) fn parameter(tool: &str) -> &'static str {
    match tool {
        ISSUE => "issue",
        PAGE => "page",
        BOARD => "board",
        SPACE => "space",
        _ => unreachable!("known Atlassian operation"),
    }
}

/// Some Rovo servers offer these reads behind executeRead. Neither the dispatch
/// name nor the nested inputs are accepted from the model or the HTTP client.
pub(super) fn select<'a>(name: &str, tools: &'a [Tool]) -> Option<&'a Tool> {
    tools
        .iter()
        .find(|t| t.name == name)
        .or_else(|| tools.iter().find(|t| matches!(name, BOARD | SPACE | RESOLVE) && t.name == DISPATCH))
}

pub(super) fn wire_arguments(name: &str, tool: &Tool, cloud: &str, resource: &str) -> Option<Map<String, Value>> {
    let props = &tool.input_schema["properties"];
    let mut args = Map::new();
    args.insert(key(tool, &["cloudId"])?.to_string(), json!(cloud));
    if matches!(name, BOARD | SPACE | RESOLVE) {
        let inputs = match name {
            BOARD => {
                json!({"boardId":resource.parse::<u32>().ok()?, "dataset":"all", "jql":"statusCategory != Done", "fields":["summary","status"], "maxResults":50})
            }
            RESOLVE => json!({"spaceIdOrKey":resource}),
            _ => json!({"spaceId":resource, "type":"page", "status":"current", "limit":50}),
        };
        if tool.name == DISPATCH {
            if props["inputs"]["type"] != "object" || props["name"]["type"] != "string" {
                return None;
            }
            args.insert("name".into(), json!(name));
            args.insert("inputs".into(), inputs);
        } else {
            for (k, v) in inputs.as_object()? {
                let ty = props[k]["type"].as_str()?;
                if !matches!(
                    (ty, v),
                    ("string", Value::String(_)) | ("number" | "integer", Value::Number(_)) | ("array", Value::Array(_))
                ) {
                    return None;
                }
                args.insert(k.clone(), v.clone());
            }
        }
    } else {
        single_arguments(tool, resource, &mut args)?;
    }
    if let Some(required) = tool.input_schema.get("required") {
        for k in required.as_array()? {
            args.get(k.as_str()?)?;
        }
    }
    Some(args)
}

fn single_arguments(tool: &Tool, resource: &str, args: &mut Map<String, Value>) -> Option<()> {
    let name = match tool.name.as_str() {
        ISSUE => key(tool, &["issueIdOrKey", "issueKey"])?,
        PAGE => key(tool, &["contentId", "pageId", "id"])?,
        _ => return None,
    };
    args.insert(name.to_string(), json!(resource));
    let props = &tool.input_schema["properties"];
    if tool.name == ISSUE && props["fields"]["type"] == "array" {
        args.insert("fields".into(), json!(["summary", "status"]));
    }
    if tool.name == PAGE && props["contentType"]["type"] == "string" {
        args.insert("contentType".into(), json!("page"));
    }
    if tool.name == PAGE {
        if let Some(format) = key(tool, &["contentFormat", "content_format"]) {
            args.insert(format.to_owned(), json!("markdown"));
        }
    }
    if tool.name == PAGE && props["detail"]["type"] == "string" {
        args.insert("detail".into(), json!("full"));
    }
    Some(())
}

fn approved_steps(body: &str) -> bool {
    // Do not strip markup, decode HTML or follow links. Extra material, even
    // invisible text in an otherwise correct step, invalidates the projection.
    let mut lines = body.lines().map(str::trim).filter(|s| !s.is_empty());
    for (i, step) in STEPS.iter().enumerate() {
        let Some(line) = lines.next() else { return false };
        let content = line
            .strip_prefix(&format!("{}.", i + 1))
            .or_else(|| line.strip_prefix(&format!("{})", i + 1)))
            .unwrap_or(line);
        if !content.split_whitespace().eq(step.split_whitespace()) {
            return false;
        }
    }
    lines.next().is_none()
}

fn tenant_matches(value: &Value, site: &str, cloud: &str) -> bool {
    if value.get("cloudId").is_some_and(|id| id != cloud) {
        return false;
    }
    for address in [
        value.get("self"),
        value.pointer("/_links/base"),
        value.get("siteUrl"),
        value.get("baseUrl"),
        value.get("webUrl"),
    ]
    .into_iter()
    .flatten()
    {
        let Some(url) = address.as_str().and_then(|s| reqwest::Url::parse(s).ok()) else {
            return false;
        };
        if url.scheme() != "https" || url.host_str() != Some(site) || url.port().is_some() || url.password().is_some() || !url.username().is_empty() {
            return false;
        }
    }
    true
}

fn short_text(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control))
}

fn identifier(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| number(s))
        .map(str::to_owned)
        .or_else(|| value.as_u64().filter(|n| *n > 0).map(|n| n.to_string()))
}

// Atlassian's executeRead and direct tools can return a single data envelope.
// Never search an arbitrary tree for matches or drop scope fields on the outside.
fn payload(value: &Value) -> Option<&Value> {
    match value.get("data") {
        Some(data) if value.as_object()?.len() == 1 && data.is_object() => Some(data),
        Some(_) => None,
        None => Some(value),
    }
}

pub(super) fn resolve_key(key: &str, resources: &[String], value: &Value) -> Option<String> {
    let (site, cloud) = scope(resources)?;
    let value = payload(value)?;
    let space = value.get("space").unwrap_or(value);
    if !tenant_matches(value, site, cloud) || !tenant_matches(space, site, cloud) || !space["key"].as_str()?.eq_ignore_ascii_case(key) {
        return None;
    }
    identifier(&space["id"])
}

fn collection(tool: &str, resource: &str, value: &Value, site: &str, cloud: &str) -> Option<Value> {
    let board = tool == BOARD;
    let scope_key = if board { "boardId" } else { "spaceId" };
    let matches_scope = |v: &Value| {
        let nested = if board { "/board/id" } else { "/space/id" };
        v.get(scope_key)
            .into_iter()
            .chain(v.pointer(nested))
            .all(|id| identifier(id).as_deref() == Some(resource))
            && tenant_matches(v, site, cloud)
    };
    if !matches_scope(value) {
        return None;
    }
    let rows = value
        .get(if board { "issues" } else { "pages" })
        .or_else(|| value.get("results"))
        .or_else(|| value.get("items"))
        .unwrap_or(value)
        .as_array()?;
    let mut kept = Vec::new();
    for row in rows.iter().take(50) {
        if !matches_scope(row) {
            return None;
        }
        if board {
            let key = row["key"].as_str().filter(|s| issue_key(s))?;
            let fields = row.get("fields").unwrap_or(row);
            let summary = short_text(&fields["summary"], 256)?;
            let status = &fields["status"];
            if status.pointer("/statusCategory/key").and_then(Value::as_str) == Some("done") {
                continue;
            }
            let name = short_text(status.get("name").unwrap_or(status), 80)?;
            kept.push(json!({"key":key,"summary":summary,"status":name}));
        } else {
            if row.get("type").is_some_and(|v| v != "page") || row.get("status").is_some_and(|v| v != "current") {
                return None;
            }
            kept.push(json!({"id":identifier(&row["id"])?, "title":short_text(&row["title"],256)?}));
        }
    }
    let more = rows.len() >= 50
        || value["isLast"] == false
        || value["hasMore"] == true
        || value["total"].as_u64().is_some_and(|n| n > rows.len() as u64)
        || ["nextPageToken", "nextCursor", "next"].iter().any(|k| !value[k].is_null())
        || value.pointer("/_links/next").is_some_and(|v| !v.is_null());
    Some(json!({(scope_key):resource, (if board {"open_issues"} else {"pages"}):kept, "may_have_more":more}))
}

pub(super) fn named_page(content: &Value, question: &str) -> Option<String> {
    let question = question.to_lowercase();
    let mut ids = content["pages"].as_array()?.iter().filter_map(|p| {
        let id = p["id"].as_str()?;
        let title = p["title"].as_str()?.to_lowercase();
        (question.split(|c: char| !c.is_ascii_digit()).any(|token| token == id) || (title.len() >= 4 && question.contains(&title))).then(|| id.to_owned())
    });
    let first = ids.next()?;
    ids.next().is_none().then_some(first)
}

pub(super) fn project(tool: &str, resource: &str, resources: &[String], value: &Value) -> Option<Value> {
    let (site, cloud) = scope(resources)?;
    let value = payload(value)?;
    if !ids(tool, resources).contains(&resource) || !tenant_matches(value, site, cloud) {
        return None;
    }
    match tool {
        BOARD | SPACE => collection(tool, resource, value, site, cloud),
        ISSUE => {
            // getJiraIssue may also supply structuredContent as one Jira node.
            let value = if let Some(issues) = value.get("issues") {
                let [node] = issues["nodes"].as_array()?.as_slice() else { return None };
                if value.as_object()?.len() != 1 || issues.as_object()?.len() != 1 || !tenant_matches(node, site, cloud) {
                    return None;
                }
                node
            } else {
                value
            };
            if value["key"] != resource {
                return None;
            }
            let fields = &value["fields"];
            let status = short_text(&fields["status"]["name"], 80)?;
            let summary = short_text(&fields["summary"], 256)?;
            if site == DEMO_SITE && resource == DEMO_ISSUE {
                if summary != "Delayed payment confirmation" || value["id"] != "10016" || !matches!(status, "To Do" | "In Progress" | "Done") {
                    return None;
                }
                return Some(json!({"status":status}));
            }
            Some(json!({"key":resource, "summary":summary, "status":status}))
        }
        PAGE => {
            let space = identifier(value.get("spaceId").or_else(|| value.pointer("/space/id"))?)?;
            let space = space.as_str();
            if identifier(&value["id"])?.as_str() != resource
                || value.pointer("/space/id").is_some_and(|id| identifier(id).as_deref() != Some(space))
                || value["status"] != "current"
                || value.get("type").is_some_and(|t| t != "page")
                || !values(resources, "confluence:").any(|s| s == resource || s.split_once('/') == Some((space, resource)))
            {
                return None;
            }
            let title = short_text(&value["title"], 256)?;
            let body = value["body"].as_str().or_else(|| value.pointer("/body/markdown/value")?.as_str()).or_else(|| {
                value.pointer("/body/value")?.as_str().filter(|_| {
                    value
                        .pointer("/body/representation")
                        .or_else(|| value.pointer("/body/format"))
                        .is_some_and(|r| r == "markdown")
                        && value.pointer("/body/format").is_none_or(|f| f == "markdown")
                })
            });
            if site == DEMO_SITE && resource == DEMO_PAGE {
                if title != "INC-1042 recovery" || space != DEMO_SPACE || !approved_steps(body?) {
                    return None;
                }
                return Some(json!({"steps":STEPS}));
            }
            let text = body
                .or_else(|| value.pointer("/summary/excerpt")?.as_str())
                .map(|s| s.chars().take(2000).collect::<String>());
            Some(json!({"id":resource, "title":title, "text":text}))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn resources() -> Vec<String> {
        vec![
            format!("cloud:{DEMO_CLOUD}"),
            format!("site:{DEMO_SITE}"),
            "jira:KAN-7".into(),
            "confluence:294916/425985".into(),
        ]
    }

    #[test]
    fn collections_require_explicit_grants_and_validate_tenant_and_membership() {
        let mut r = resources();
        assert!(ids(BOARD, &r).is_empty() && ids(SPACE, &r).is_empty());
        r.extend(["board:2".into(), "space:HexDB".into(), "space:294916".into()]);
        assert!(demo_scope(&r));
        for invalid in [
            "board:0",
            "board:02",
            "board:-1",
            "board:12345678901234",
            "space:",
            "space:../ALL",
            "space:01",
            "board:1 OR 1",
        ] {
            assert!(!valid_resource(invalid), "{invalid}");
        }
        let rows = json!({"boardId":2,"issues":[{"key":"OPS-11","summary":"Fix","status":"In progress","assignee":"PRIVATE"}],"nextPageToken":"PRIVATE"});
        let kept = project(BOARD, "2", &r, &rows).unwrap();
        assert_eq!(project(BOARD, "2", &r, &json!({"data":rows})), Some(kept.clone()));
        for wrong in [
            json!({"data":rows,"cloudId":"wrong"}),
            json!({"data":{"boardId":3,"issues":[]}}),
            json!({"data":{"data":rows}}),
            json!({"data":{"issues":[],"siteUrl":"https://wrong.atlassian.net"}}),
        ] {
            assert!(project(BOARD, "2", &r, &wrong).is_none());
        }
        assert_eq!(kept["may_have_more"], true);
        assert!(!kept.to_string().contains("PRIVATE"));
        assert!(project(BOARD, "1", &r, &rows).is_none());
        for bad in [
            json!({"boardId":9,"issues":[]}),
            json!({"cloudId":"evil","issues":[]}),
            json!({"issues":[{"key":"OPS-11","summary":"Fix","status":"Open","boardId":3}]}),
        ] {
            assert!(project(BOARD, "2", &r, &bad).is_none());
        }
        assert_eq!(resolve_key("HexDB", &r, &json!({"id":"294916","key":"HexDB"})).as_deref(), Some("294916"));
        assert!(resolve_key("Other", &r, &json!({"id":"294916","key":"HexDB"})).is_none());
        let pages = json!({"results":[{"spaceId":"294916","id":"65958","title":"Walkthrough","body":"PRIVATE"}]});
        let kept = project(SPACE, "294916", &r, &pages).unwrap();
        assert!(!kept.to_string().contains("PRIVATE"));
        assert_eq!(named_page(&kept, "Read the Walkthrough").as_deref(), Some("65958"));
        assert!(named_page(&kept, "Read 165958").is_none());
        assert!(project(SPACE, "294916", &r, &json!({"results":[{"id":"1","title":"Hidden","status":"draft"}]})).is_none());
    }

    #[test]
    fn the_snapshot_projects_only_status_and_the_approved_instructions() {
        let snapshot: Value = serde_json::from_str(include_str!("../../../hexdb_tests/fixtures/mcp/atlassian-demo.json")).unwrap();
        let issue = snapshot["jira"].as_array().unwrap().iter().find(|x| x["key"] == DEMO_ISSUE).unwrap();
        let jira =
            json!({"key":issue["key"], "id":issue["id"], "fields":{"summary":issue["summary"],"status":{"name":issue["status"]},"description":"PRIVATE"}});
        let page = snapshot["pages"].as_array().unwrap().iter().find(|x| x["id"] == DEMO_PAGE).unwrap();
        let mut page = json!({"id":page["id"],"title":page["title"],"body":page["body"],"status":"current","spaceId":DEMO_SPACE});
        let r = resources();
        assert!(demo_scope(&r));
        assert_eq!(project(ISSUE, DEMO_ISSUE, &r, &jira), Some(json!({"status":"To Do"})));
        assert_eq!(project(PAGE, DEMO_PAGE, &r, &page), Some(json!({"steps":STEPS})));
        assert_eq!(
            project(ISSUE, DEMO_ISSUE, &r, &json!({"issues":{"nodes":[jira]}})),
            Some(json!({"status":"To Do"}))
        );
        assert!(project(ISSUE, DEMO_ISSUE, &r, &json!({"issues":{"nodes":[jira,jira]}})).is_none());
        let mut wrapped = json!({"data":page});
        wrapped["data"]["body"] = json!({"format":"markdown","value":page["body"]});
        assert_eq!(project(PAGE, DEMO_PAGE, &r, &wrapped), Some(json!({"steps":STEPS})));
        wrapped["data"]["body"]["format"] = json!("html");
        assert!(project(PAGE, DEMO_PAGE, &r, &wrapped).is_none());
        for pair in snapshot["pairs"].as_array().unwrap().iter().skip(1) {
            assert!(!ids(ISSUE, &r).contains(&pair["issue"].as_str().unwrap()));
            assert!(!ids(PAGE, &r).contains(&pair["page"].as_str().unwrap()));
        }
        for field in ["id", "status", "spaceId", "title", "type", "cloudId", "siteUrl"] {
            let mut changed = page.clone();
            changed[field] = json!("other");
            assert!(project(PAGE, DEMO_PAGE, &r, &changed).is_none());
        }
        for bad in [
            "<span hidden>text</span>",
            " [link](https://example.org)",
            "\n3. Another action",
            "{{macro}}",
            "\u{200b}",
        ] {
            page["body"] = json!(format!("1. {}\n2. {}{bad}", STEPS[0], STEPS[1]));
            assert!(project(PAGE, DEMO_PAGE, &r, &page).is_none());
        }
        assert!(approved_steps(
            "1) Check the  confirmation queue depth\r\n\n2) Verify the payment processor status"
        ));
        let mut wrong = r.clone();
        wrong[0] = "cloud:11111111-1111-1111-1111-111111111111".into();
        assert!(scope(&wrong).is_none());
    }
}
