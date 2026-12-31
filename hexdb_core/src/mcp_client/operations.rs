// HexDB Core MCP client: what may be read from each provider
//
// An operation is one approved use of one provider's tool: the arguments HexDB accepts
// for it, how they become the tool's, and which fields of the answer are kept. HexDB
// writes all of it, descriptions included. A server's own descriptions and schemas are
// never shown to a model; its schema is only fingerprinted, so a tool that changes is
// refused until an administrator looks at it again.
//
// Arguments are narrow because a model that has read local records could otherwise send
// them out in a request, or be told to by text planted in one:
//
//   resources   (a repository) must be on the connection's list.
//   free text   (a documentation search) may use only words, and punctuation, from the
//               user's own question. This is checked here, not left to the model.

use super::{atlassian, presets, Reply, Tool};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

/// Longest free-text argument, in characters.
const MAX_QUERY: usize = 300;
/// Most results kept from a search.
const MAX_RESULTS: usize = 5;
/// Longest text kept from one result, in characters.
const MAX_TEXT: usize = 2_000;

/// A link the server decided may be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub title: String,
    pub url: String,
}

/// A checked request: the tool's arguments, and what it reads.
#[derive(Debug, PartialEq)]
pub struct Prepared {
    pub arguments: Map<String, Value>,
    pub resource: Option<String>,
}

/// What's kept of an answer.
#[derive(Debug, PartialEq)]
pub struct Projected {
    pub content: Value,
    pub links: Vec<Link>,
}

#[derive(Clone, Copy)]
pub struct Operation<'a> {
    pub id: &'a str,
    pub provider: &'static str,
    /// The provider's tool.
    pub tool: &'a str,
    pub title: &'static str,
    /// For the model.
    description: &'static str,
    /// Every argument HexDB sends the tool.
    sends: &'static [&'static str],
    kind: Kind<'a>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind<'a> {
    Custom(&'a super::custom::Policy),
    Documentation,
    GithubLatestRelease,
    Atlassian,
    Scoped,
}

pub const GITHUB_REPOSITORY: &str = "dreaminhex/hexdb";

pub const OPERATIONS: &[Operation<'static>] = &[
    Operation {
        id: "aws.search", provider: "aws", tool: "aws___search_documentation", title: "Search AWS documentation",
        description: "Search public AWS documentation. Use only words in the user's current question.",
        sends: &["search_phrase"], kind: Kind::Documentation,
    },
    Operation {
        id: "cosmos.containers", provider: "azure-cosmos-db", tool: "list_collections", title: "List container names in an approved database",
        description: "List Azure Cosmos DB container names for one approved database.", sends: &["database"], kind: Kind::Scoped,
    },
    Operation {
        id: "bigquery.table", provider: "google-bigquery", tool: "get_table_info", title: "Read BigQuery column names",
        description: "List top-level column names in an approved BigQuery table.", sends: &["projectId", "datasetId", "tableId"], kind: Kind::Scoped,
    },
    Operation {
        id: "snowflake.table", provider: "snowflake", tool: "hexdb_table_schema", title: "Read Snowflake column names",
        description: "List column names in an approved Snowflake table.", sends: &["table_id"], kind: Kind::Scoped,
    },
    Operation {
        id: "databricks.table", provider: "databricks", tool: "main__hexdb__table_schema", title: "Read Unity Catalog column names",
        description: "List column names in an approved Databricks table.", sends: &["table_id"], kind: Kind::Scoped,
    },
    Operation {
        id: "atlas.cluster", provider: "mongodb-atlas", tool: "atlas-inspect-cluster", title: "Read an Atlas cluster's status",
        description: "Read an approved MongoDB Atlas cluster's state, pause status and MongoDB version.", sends: &["projectId", "clusterName"], kind: Kind::Scoped,
    },
    Operation {
        id: "neon.project", provider: "neon", tool: "describe_project", title: "Read Neon project metadata",
        description: "Read an approved Neon project's name, region and PostgreSQL version.", sends: &["project_id"], kind: Kind::Scoped,
    },
    Operation {
        id: "confluent.cluster", provider: "confluent-cloud", tool: "read_cluster", title: "Read a Kafka cluster's status",
        description: "Read an approved Confluent Cloud Kafka cluster's phase, cloud and region.", sends: &["environment_id", "cluster_id"], kind: Kind::Scoped,
    },
    Operation {
        id: "stripe.invoice", provider: "stripe", tool: "retrieve_invoice", title: "Read a sandbox invoice status",
        description: "Read a sandbox invoice status.", sends: &["invoice"], kind: Kind::Scoped,
    },
    Operation {
        id: "notion.page", provider: "notion", tool: "notion-fetch", title: "Read one approved Notion page",
        description: "Read one approved Notion page.", sends: &["id"], kind: Kind::Scoped,
    },
    Operation {
        id: "sentry.issue", provider: "sentry", tool: "get_issue_details", title: "Read an issue summary in the approved Sentry project",
        description: "Read an issue summary in the approved Sentry project.", sends: &["organizationSlug","issueId"], kind: Kind::Scoped,
    },
    Operation {
        id: "supabase.tables", provider: "supabase", tool: "list_tables", title: "List public table and column names in a development project",
        description: "List public table and column names in a development project.", sends: &["schemas","verbose"], kind: Kind::Scoped,
    },
    Operation {
        id: "linear.issue", provider: "linear", tool: "get_issue", title: "Read the status of a Linear issue",
        description: "Read the status of a Linear issue.", sends: &["id"], kind: Kind::Scoped,
    },
    Operation {
        id: "jira.board", provider: "atlassian", tool: atlassian::BOARD, title: "List open issues on approved Jira boards and their backlogs",
        description: "List up to 50 open Jira issues per approved board, including its backlog, with keys, summaries and status. Use for open work. This is the whole board, not a personal assignment filter.", sends: &[], kind: Kind::Atlassian,
    },
    Operation {
        id: "confluence.space", provider: "atlassian", tool: atlassian::SPACE, title: "List published pages in approved Confluence spaces",
        description: "List up to 50 current page titles and IDs per approved Confluence space. When page reads are also approved, a page named in the question may include its text.", sends: &[], kind: Kind::Atlassian,
    },
    Operation {
        id: "jira.issue", provider: "atlassian", tool: atlassian::ISSUE, title: "Read an approved Jira issue",
        description: "Read a Jira issue status by its approved key.", sends: &[], kind: Kind::Atlassian,
    },
    Operation {
        id: "confluence.page", provider: "atlassian", tool: atlassian::PAGE, title: "Read an approved Confluence page",
        description: "Read a published Confluence page by its approved ID.", sends: &[], kind: Kind::Atlassian,
    },
    Operation {
        id: "learn.search",
        provider: "microsoft-learn",
        tool: "microsoft_docs_search",
        title: "Search Microsoft's documentation",
        description: "Search Microsoft's official public documentation. Build 'query' only from words in the user's current question: other words, such as ones from this database, are refused.",
        sends: &["query"],
        kind: Kind::Documentation,
    },
    Operation {
        id: "github.latest_release",
        provider: "github",
        tool: "get_latest_release",
        title: "Read a repository's latest release",
        description: "Read the latest release of a GitHub repository: its tag, name, publication date and link.",
        sends: &["owner", "repo"],
        kind: Kind::GithubLatestRelease,
    },
];

pub fn operation(provider: &str, id: &str) -> Option<&'static Operation<'static>> {
    for_provider(provider).find(|o| o.id == id)
}

pub fn for_provider(provider: &str) -> impl Iterator<Item = &'static Operation<'static>> + use<'_> {
    OPERATIONS.iter().filter(move |o| o.provider == provider)
}

/// What a provider's connections are limited to when there's only one choice.
pub fn only_resources(provider: &str) -> &'static [&'static str] {
    if provider == "github" {
        &[GITHUB_REPOSITORY]
    } else {
        &[]
    }
}

/// Whether `resource` is one this provider's connections may be limited to.
pub fn valid_resource(provider: &str, resource: &str) -> bool {
    match provider {
        "github" => resource == GITHUB_REPOSITORY,
        "atlassian" => atlassian::valid_resource(resource),
        _ => presets::valid(provider, resource),
    }
}

/// `owner/name`, in the characters GitHub allows.
fn repository(text: &str) -> Option<(&str, &str)> {
    let (owner, name) = text.split_once('/')?;
    let ok = |part: &str, more: &[u8], most: usize| {
        !part.is_empty() && part.len() <= most && !part.bytes().all(|c| c == b'.') && part.bytes().all(|c| c.is_ascii_alphanumeric() || more.contains(&c))
    };
    (ok(owner, b"-", 39) && ok(name, b"-_.", 100)).then_some((owner, name))
}

fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Applied both to the free-text input and the final serialized arguments.
pub(super) fn safe_arguments(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.len() <= 4096
        // Check the token prefix on a word boundary. TASK-27 is a valid issue key.
        && !lower.match_indices("sk-").any(|(at, _)| at == 0 || !lower.as_bytes()[at - 1].is_ascii_alphanumeric())
        && ![
            "ghp_",
            "github_pat_",
            "gho_",
            "ghs_",
            "bearer ",
            "sk_live_",
            "sk_test_",
            "xoxb-",
            "client_secret",
            "api_key",
            "access_token",
            "private key",
            "https://",
            "http://",
            "@",
        ]
        .iter()
        .any(|s| lower.contains(s))
}

/// A free-text argument, if the question already holds every word of it.
fn from_question(text: &str, question: &str) -> Result<String, String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() || text.chars().count() > MAX_QUERY {
        return Err(format!("Give 1 to {MAX_QUERY} characters."));
    }
    if !safe_arguments(&text)
        || text.split_whitespace().any(|word| {
            word.len() > 64 || (word.len() >= 28 && word.bytes().all(|b| b.is_ascii_alphanumeric())) || word.bytes().filter(u8::is_ascii_digit).count() >= 12
        })
    {
        return Err("Search text cannot contain a credential, address or long identifier.".into());
    }
    let known = words(question);
    let new_mark = text.chars().any(|c| !c.is_alphanumeric() && c != ' ' && !question.contains(c));
    if new_mark || words(&text).is_empty() || !words(&text).is_subset(&known) {
        return Err("Only words from the user's current question may be sent. Use those words exactly as they're written there.".into());
    }
    Ok(text)
}

impl<'a> Operation<'a> {
    pub(super) fn custom(id: &'a str, policy: &'a super::custom::Policy) -> Option<Self> {
        let tool = id.strip_prefix("custom.")?;
        policy.valid(tool).then_some(Self {
            id,
            tool,
            provider: "custom",
            title: "Read an approved resource",
            description: "Look up one resource from the approved list.",
            sends: &[],
            kind: Kind::Custom(policy),
        })
    }

    /// The tool's name for a model: `external_learn_search`.
    pub fn tool_name(&self) -> String {
        format!("external_{}", self.id.replace('.', "_"))
    }

    pub fn description(&self) -> &'static str {
        self.description
    }

    /// Whether it can run on a connection limited to these resources.
    pub fn usable(&self, resources: &[String]) -> bool {
        match self.kind {
            Kind::GithubLatestRelease => resources.iter().any(|r| r == GITHUB_REPOSITORY),
            Kind::Atlassian => !atlassian::ids(self.tool, resources).is_empty(),
            Kind::Scoped => !resources.is_empty() && resources.iter().all(|s| presets::valid(self.provider, s)),
            Kind::Documentation | Kind::Custom(_) => true,
        }
    }

    /// The arguments HexDB accepts, as a schema for a model.
    pub fn input_schema(&self, resources: &[String]) -> Value {
        let (properties, required) = match self.kind {
            Kind::Custom(policy) => (
                json!({(policy.argument.as_str()):{"type":"string","enum":policy.values}}),
                json!([policy.argument]),
            ),
            Kind::Scoped => {
                let key = presets::input_name(self.provider);
                (json!({(key): {"type":"string","enum":resources}}), json!([key]))
            }
            Kind::Atlassian => {
                let key = atlassian::parameter(self.tool);
                (json!({(key): {"type":"string","enum":atlassian::ids(self.tool,resources)}}), json!([key]))
            }
            Kind::Documentation => (
                json!({ "query": { "type": "string", "description": "Search words, all taken from the user's question." } }),
                json!(["query"]),
            ),
            Kind::GithubLatestRelease => (json!({ "repository": { "type": "string", "enum": resources } }), json!(["repository"])),
        };
        json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
    }

    /// Check a request's arguments and build the tool's. An error says what's wrong, for
    /// the model or the caller; it never repeats the argument.
    pub fn prepare(&self, input: &Value, question: &str, resources: &[String]) -> Result<Prepared, String> {
        let name = match self.kind {
            Kind::Custom(policy) => return policy.prepare(input),
            Kind::Scoped => presets::input_name(self.provider),
            Kind::Atlassian => atlassian::parameter(self.tool),
            Kind::Documentation => "query",
            Kind::GithubLatestRelease => "repository",
        };
        let given = input.as_object().filter(|o| o.len() == 1).and_then(|o| o.get(name)).and_then(Value::as_str);
        let given = given.ok_or_else(|| format!("Give '{name}', a string, and nothing else."))?;
        let (arguments, resource) = match self.kind {
            Kind::Custom(_) => unreachable!("handled above"),
            Kind::Scoped => {
                let id = resources
                    .iter()
                    .find(|r| *r == given)
                    .ok_or("That resource is outside this connection's scope.")?;
                let args = presets::args(self.provider, id).ok_or("The resource is invalid.")?;
                (args, Some(id.clone()))
            }
            Kind::Atlassian => {
                if !atlassian::ids(self.tool, resources).contains(&given) {
                    return Err("This connection cannot read that Atlassian resource.".into());
                }
                (json!({}), Some(given.to_string()))
            }
            Kind::Documentation => (json!({ (self.sends[0]): from_question(given, question)? }), None),
            Kind::GithubLatestRelease => {
                // The connection's own spelling is what's sent.
                let allowed = resources
                    .iter()
                    .find(|r| *r == GITHUB_REPOSITORY && r.eq_ignore_ascii_case(given))
                    .ok_or("This connection may not read that repository.")?;
                let (owner, repo) = repository(allowed).ok_or("This connection may not read that repository.")?;
                (json!({ "owner": owner, "repo": repo }), Some(allowed.clone()))
            }
        };
        let Value::Object(arguments) = arguments else { unreachable!("built above") };
        Ok(Prepared { arguments, resource })
    }

    pub(super) fn find<'t>(&self, tools: &'t [Tool]) -> Option<&'t Tool> {
        if self.kind == Kind::Atlassian {
            return atlassian::select(self.tool, tools);
        }
        if self.provider == "azure-cosmos-db" {
            return tools.iter().find(|t| matches!(t.name.as_str(), "list_collections" | "listCollections" | "list_containers"));
        }
        tools.iter().find(|t| t.name == self.tool)
    }

    /// Space keys can require a second schema. Bind that schema to the approval too.
    pub(super) fn print(&self, tool: &Tool, tools: &[Tool]) -> String {
        let print = fingerprint(tool);
        if self.kind == Kind::Atlassian && self.tool == atlassian::SPACE {
            if let Some(lookup) = atlassian::select(atlassian::RESOLVE, tools) {
                let pair = format!("{print}:{}", fingerprint(lookup));
                return blake3::hash(pair.as_bytes()).to_hex()[..32].to_string();
            }
        }
        print
    }

    /// Whether the tool takes what HexDB sends, and needs nothing more.
    pub fn fits(&self, tool: &Tool) -> bool {
        if let Kind::Custom(policy) = self.kind {
            return policy.fits(tool);
        }
        if self.kind == Kind::Atlassian {
            return atlassian::wire_arguments(self.tool, tool, "", "1").is_some();
        }
        self.fields(tool).is_some()
    }

    // Some hosted servers use camelCase and others use snake_case. Bind the
    // exact spelling to discovery and the approved fingerprint on every read.
    fn fields(&self, tool: &Tool) -> Option<&'static [&'static str]> {
        if presets::fits(tool, self.sends) {
            return Some(self.sends);
        }
        let variants: &[&'static [&'static str]] = match self.provider {
            "azure-cosmos-db" => &[&["databaseName"], &["database_name"], &["databaseId"]],
            "confluent-cloud" => &[&["environment_id", "id"], &["environmentId", "clusterId"]],
            "snowflake" => &[&["TABLE_ID"]],
            _ => &[],
        };
        variants.iter().copied().find(|keys| presets::fits(tool, keys))
    }

    pub(super) fn arguments(&self, tool: &Tool, prepared: &Prepared, resources: &[String]) -> Option<Map<String, Value>> {
        if self.kind == Kind::Atlassian {
            let (_, cloud) = atlassian::scope(resources)?;
            return atlassian::wire_arguments(self.tool, tool, cloud, prepared.resource.as_deref()?);
        }
        if matches!(self.kind, Kind::Scoped) {
            let fields = self.fields(tool)?;
            return self.sends.iter().zip(fields).map(|(key, wire)| {
                Some((wire.to_string(), prepared.arguments.get(*key)?.clone()))
            }).collect();
        }
        Some(prepared.arguments.clone())
    }

    /// Keep the fields this operation is for. `None` when the answer isn't what the tool gives.
    pub fn project(&self, reply: &Reply, prepared: &Prepared, resources: &[String]) -> Option<Projected> {
        // Some servers give structured results, others the same JSON as text.
        let mut parsed = reply.structured.clone().or_else(|| serde_json::from_str(reply.text.first()?).ok())?;
        // Some built-ins put the same result in a single data object. Keep
        // custom schemas and the stricter Atlassian envelope checks separate.
        if !matches!(self.kind, Kind::Custom(_) | Kind::Atlassian) && parsed.as_object().is_some_and(|o| o.len() == 1) && parsed["data"].is_object() {
            parsed = parsed["data"].take();
        }
        match self.kind {
            Kind::Custom(policy) => policy.project(&parsed),
            Kind::Scoped => {
                let content = presets::project(self.provider, prepared.resource.as_deref()?, &parsed)?;
                Some(Projected { content, links: vec![] })
            }
            Kind::Atlassian => {
                let content = atlassian::project(self.tool, prepared.resource.as_deref()?, resources, &parsed)?;
                Some(Projected { content, links: vec![] })
            }
            Kind::Documentation if self.provider == "aws" => {
                let mut results = Vec::new();
                let mut links = Vec::new();
                let items = parsed["content"]["result"].as_array()?;
                for item in items.iter().take(MAX_RESULTS) {
                    let Some(url) = item["url"].as_str().and_then(|s| link(s, "docs.aws.amazon.com")) else { continue };
                    let title = cut(item["title"].as_str()?, 200);
                    let text = cut(item["context"].as_str()?, MAX_TEXT);
                    results.push(json!({"title":title, "url":url, "text":text}));
                    links.push(Link { title, url });
                }
                Some(Projected { content: json!({"results":results}), links })
            }
            Kind::Documentation => {
                let (mut results, mut links) = (Vec::new(), Vec::new());
                for item in parsed["results"].as_array()?.iter().take(MAX_RESULTS) {
                    let title = cut(item["title"].as_str()?, 200);
                    let url = link(item["contentUrl"].as_str()?, "learn.microsoft.com");
                    results.push(json!({ "title": title, "url": url, "text": item["content"].as_str().map(|t| cut(t, MAX_TEXT)) }));
                    if let Some(url) = url.filter(|url| !links.iter().any(|l: &Link| l.url == *url)) {
                        links.push(Link { title, url });
                    }
                }
                Some(Projected {
                    content: json!({ "results": results }),
                    links,
                })
            }
            Kind::GithubLatestRelease => {
                let text = |key: &str, most: usize| parsed[key].as_str().map(|t| cut(t, most));
                let (tag, repository) = (text("tag_name", 200)?, prepared.resource.as_deref()?);
                // Under this repository's own address, or no link at all.
                if parsed["draft"] == true
                    || parsed["prerelease"] == true
                    || tag.is_empty()
                    || tag.len() > 200
                    || tag.contains(['<', '>'])
                    || tag.chars().any(char::is_control)
                {
                    return None;
                }
                let ours = format!("/{repository}/releases/tag/{tag}");
                let url = parsed["html_url"]
                    .as_str()
                    .and_then(|u| link(u, "github.com"))
                    .filter(|u| Url::parse(u).is_ok_and(|u| u.path() == ours));
                let content = json!({
                    "repository": repository, "tag": tag, "name": text("name", 200), "published_at": text("published_at", 40),
                    "prerelease": parsed["prerelease"].as_bool(), "url": url,
                });
                Some(Projected {
                    content,
                    links: url
                        .map(|url| Link {
                            title: format!("{repository} {tag}"),
                            url,
                        })
                        .into_iter()
                        .collect(),
                })
            }
        }
    }
}

fn cut(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((at, _)) => format!("{}… (shortened)", &text[..at]),
        None => text.to_string(),
    }
}

/// An https link on the provider's own host, or nothing.
fn link(url: &str, host: &str) -> Option<String> {
    if url.len() > 2048 {
        return None;
    }
    let mut url = Url::parse(url).ok()?;
    url.set_fragment(None);
    url.set_query(None);
    let ok = url.scheme() == "https" && url.host_str() == Some(host) && url.port().is_none() && url.username().is_empty() && url.password().is_none();
    ok.then(|| url.to_string())
}

/// What an administrator approves: the tool's name, its arguments and whether it says it
/// only reads. Wording (descriptions, titles) may change; HexDB doesn't use the server's.
pub fn fingerprint(tool: &Tool) -> String {
    let shape = json!([tool.name, shape(&tool.input_schema), tool.says_read_only]).to_string();
    blake3::Hash::from(blake3::derive_key("HexDB 2026 MCP tool fingerprint v1", shape.as_bytes())).to_hex()[..32].to_string()
}

/// A schema without its wording, keys in order.
fn shape(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            // An argument may itself be called "title"; its value is a schema, not text.
            let mut kept: Vec<_> = map
                .iter()
                .filter(|(k, v)| !(v.is_string() && matches!(k.as_str(), "description" | "title" | "$comment")))
                .collect();
            kept.sort_by_key(|(k, _)| *k);
            Value::Object(kept.into_iter().map(|(k, v)| (k.clone(), shape(v))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(shape).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn learn() -> &'static Operation<'static> {
        operation("microsoft-learn", "learn.search").unwrap()
    }

    fn release() -> &'static Operation<'static> {
        operation("github", "github.latest_release").unwrap()
    }

    #[test]
    fn a_search_may_only_use_the_questions_own_words() {
        let question = "Which incidents mention Azure SQL failover, and what does Microsoft say about C# retries?";
        let prepare = |query: &str| learn().prepare(&json!({ "query": query }), question, &[]);
        assert_eq!(
            prepare("azure  SQL failover").unwrap().arguments,
            *json!({ "query": "azure SQL failover" }).as_object().unwrap()
        );
        assert!(prepare("C# retries").is_ok());
        // A customer's name, a key, a number or an address read from a record.
        for smuggled in [
            "Azure SQL failover Contoso",
            "failover 4111111111111111",
            "failovers",
            "azure@sql",
            "SQL: failover",
            "",
            "  ",
            ", ?",
        ] {
            let refused = prepare(smuggled).unwrap_err();
            assert!(!refused.contains("Contoso") && !refused.contains("4111"), "{refused}");
        }
        assert!(prepare(&"azure ".repeat(100)).is_err());
        assert!(safe_arguments(&json!({"id":"TASK-27"}).to_string()));
        for value in ["ghp_private", "sk-private", "user@example.org", "4111111111111111", "Bearer private"] {
            assert!(learn().prepare(&json!({"query":value}), value, &[]).is_err());
        }
        for bad in [json!({}), json!({ "query": 1 }), json!({ "query": "azure", "note": "Contoso" }), json!("azure")] {
            assert!(learn().prepare(&bad, question, &[]).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_release_is_read_only_from_a_listed_repository() {
        let listed = vec!["dreaminhex/hexdb".to_string()];
        let prepare = |repository: &str| release().prepare(&json!({ "repository": repository }), "", &listed);
        let ok = prepare("DreamInHex/HexDB").unwrap();
        assert_eq!(
            (Value::Object(ok.arguments), ok.resource.as_deref()),
            (json!({ "owner": "dreaminhex", "repo": "hexdb" }), Some("dreaminhex/hexdb"))
        );
        for other in ["octo/other", "dreaminhex/hexdb/../other", "octo", ""] {
            assert!(prepare(other).is_err(), "{other}");
        }
        assert!(!release().usable(&[]));
        for (resource, ok) in [
            ("dreaminhex/hexdb", true),
            ("a/b", false),
            ("a-b/c_d.e", false),
            ("a", false),
            ("a/b/c", false),
            ("a/..", false),
            ("a b/c", false),
            ("/b", false),
            ("a/", false),
        ] {
            assert_eq!(valid_resource("github", resource), ok, "{resource}");
        }
        assert!(!valid_resource("microsoft-learn", "a/b"));
    }

    #[test]
    fn answers_keep_only_the_named_fields_and_the_providers_own_links() {
        let nothing = Prepared {
            arguments: Map::new(),
            resource: None,
        };
        let reply = |value: Value| Reply {
            structured: Some(value),
            text: vec![],
        };
        let found = json!({ "results": [
            { "id": "x", "title": "Failover", "content": "y".repeat(5000), "contentUrl": "https://learn.microsoft.com/a", "extensionData": { "internal": "hidden" } },
            { "title": "Elsewhere", "content": null, "contentUrl": "https://learn.microsoft.com.evil.example/a" },
            { "title": "Script", "contentUrl": "javascript:alert(1)" },
        ] });
        let kept = learn().project(&reply(found.clone()), &nothing, &[]).unwrap();
        assert_eq!(learn().project(&reply(json!({"data":found})), &nothing, &[]).unwrap().content, kept.content);
        assert_eq!(
            kept.links,
            vec![Link {
                title: "Failover".into(),
                url: "https://learn.microsoft.com/a".into()
            }]
        );
        assert_eq!(
            (kept.content["results"][1]["url"].is_null(), kept.content["results"][2]["url"].is_null()),
            (true, true)
        );
        assert!(kept.content["results"][0]["text"].as_str().unwrap().chars().count() < 2_100);
        assert!(!kept.content.to_string().contains("hidden"));
        assert!(learn().project(&reply(json!({ "other": 1 })), &nothing, &[]).is_none());

        let asked = Prepared {
            arguments: Map::new(),
            resource: Some("dreaminhex/hexdb".into()),
        };
        let answer = json!({ "tag_name": "v1.2", "name": "1.2", "body": "Fixes", "published_at": "2026-12-01T00:00:00Z", "prerelease": false, "html_url": "https://github.com/dreaminhex/hexdb/releases/tag/v1.2", "author": { "login": "someone" } });
        let kept = release()
            .project(
                &Reply {
                    structured: None,
                    text: vec![answer.to_string()],
                },
                &asked,
                &[],
            )
            .unwrap();
        assert_eq!((kept.content["tag"].as_str(), kept.links.len()), (Some("v1.2"), 1));
        assert_eq!(release().project(&reply(json!({"data":answer})), &asked, &[]).unwrap().content, kept.content);
        assert!(release().project(&reply(json!({"data":answer,"draft":true})), &asked, &[]).is_none());
        assert!(!kept.content.to_string().contains("someone"));
        assert!(!kept.content.to_string().contains("Fixes"));
        assert!(release().project(&reply(json!({"tag_name":"rc","prerelease":true})), &asked, &[]).is_none());
        let mut elsewhere = answer.clone();
        elsewhere["html_url"] = json!("https://github.com/other/tool/releases");
        assert!(release().project(&reply(elsewhere), &asked, &[]).unwrap().links.is_empty());
        assert!(release()
            .project(
                &Reply {
                    structured: None,
                    text: vec!["not JSON".into()]
                },
                &asked,
                &[]
            )
            .is_none());
    }

    #[test]
    fn the_five_offline_contracts_restrict_input_schema_and_projection() {
        for (provider, id, data) in [
            (
                "stripe",
                "sandbox:in_demo",
                json!({"id":"in_demo","livemode":false,"status":"paid","currency":"usd","amount_due":4900}),
            ),
            (
                "notion",
                "0123456789abcdef0123456789abcdef",
                json!({"type":"page","id":"0123456789abcdef0123456789abcdef","title":"Retention","text":"30 days"}),
            ),
            (
                "sentry",
                "org/demo/BUG-27",
                json!({"organizationSlug":"org","projectSlug":"demo","issueId":"BUG-27","count":12,"title":"Retries","status":"open"}),
            ),
            (
                "supabase",
                "development:abcdefghijklmnopqrst",
                json!({"tables":[{"name":"public.customers","columns":[{"name":"id"},{"name":"email"}],"rows":["MARKER"]}]}),
            ),
            ("linear", "BUG-27", json!({"identifier":"BUG-27","status":"Done"})),
        ] {
            let op = for_provider(provider).next().unwrap();
            let resources = vec![id.to_owned()];
            let key = presets::input_name(provider);
            let prepared = op.prepare(&json!({(key): id}), "", &resources).unwrap();
            assert!(op.prepare(&json!({(key):"other"}), "", &resources).is_err());
            assert!(op.prepare(&json!({(key):id,"sql":"SELECT 1"}), "", &resources).is_err());
            let mut props = json!({});
            for (k, v) in &prepared.arguments {
                props[k] = json!({"type":if v.is_array() {"array"} else if v.is_boolean() {"boolean"} else {"string"}});
            }
            let mut tool = Tool {
                name: op.tool.into(),
                description: String::new(),
                input_schema: json!({"type":"object","properties":props}),
                says_read_only: true,
            };
            assert!(op.fits(&tool), "{provider}");
            let print = fingerprint(&tool);
            tool.input_schema["required"] = json!(["extra"]);
            assert_ne!(print, fingerprint(&tool));
            assert!(!op.fits(&tool));
            let mut result = data;
            result["private"] = json!("MARKER");
            let reply = |value| Reply {
                structured: Some(value),
                text: vec![],
            };
            let projected = op.project(&reply(result.clone()), &prepared, &resources).unwrap();
            assert!(!projected.content.to_string().contains("MARKER"));
            let wrapped = Reply {
                structured: None,
                text: vec![json!({"data":result}).to_string()],
            };
            assert_eq!(op.project(&wrapped, &prepared, &resources).unwrap().content, projected.content, "{provider}");
            let conflicting = Reply {
                structured: Some(json!({"data":result,"error":true})),
                text: wrapped.text,
            };
            assert!(op.project(&conflicting, &prepared, &resources).is_none(), "{provider}");
            assert!(op.project(&reply(json!({})), &prepared, &resources).is_none());
            if provider == "stripe" {
                result["livemode"] = json!(true);
                assert!(op.project(&reply(result), &prepared, &resources).is_none());
            }
        }
        assert!(!valid_resource("supabase", "production:abcdefghijklmnopqrst"));
        assert!(!valid_resource("stripe", "live:in_demo"));
        assert!(!valid_resource("sentry", "../demo/BUG-27"));
    }

    #[test]
    fn a_changed_tool_has_another_fingerprint_and_reworded_one_does_not() {
        let tool = |schema: Value, says_read_only| Tool {
            name: "t".into(),
            description: "one".into(),
            input_schema: schema,
            says_read_only,
        };
        let one = tool(
            json!({ "type": "object", "properties": { "query": { "type": "string", "description": "a" } } }),
            true,
        );
        let reworded = Tool {
            description: "two".into(),
            ..tool(
                json!({ "properties": { "query": { "description": "b", "type": "string" } }, "type": "object" }),
                true,
            )
        };
        assert_eq!(fingerprint(&one), fingerprint(&reworded));
        for changed in [
            tool(
                json!({ "type": "object", "properties": { "query": { "type": "string" }, "title": { "type": "string" } } }),
                true,
            ),
            tool(json!({ "type": "object", "properties": { "query": { "type": "array" } } }), true),
            tool(one.input_schema.clone(), false),
            Tool {
                name: "u".into(),
                ..one.clone()
            },
        ] {
            assert_ne!(fingerprint(&one), fingerprint(&changed));
        }
        assert!(learn().fits(&one));
        assert!(!learn().fits(&tool(
            json!({ "properties": { "query": {}, "tenant": {} }, "required": ["query", "tenant"] }),
            true
        )));
        assert!(!learn().fits(&tool(json!({ "properties": { "q": {} } }), true)));
    }
}
