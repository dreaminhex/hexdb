//! Resource-scoped reads. A provider's discovery must match before enabling a read.
use super::{cloud, Tool};
use serde_json::{json, Value};

pub(super) fn part(s: &str) -> bool {
    (1..=96).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn key(s: &str) -> bool {
    s.split_once('-').is_some_and(|(team, n)| {
        (1..=24).contains(&team.len())
            && team.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && (1..=18).contains(&n.len())
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}

pub(super) fn valid(provider: &str, item: &str) -> bool {
    match provider {
        "stripe" => item.strip_prefix("sandbox:in_").is_some_and(part),
        "notion" => {
            let compact = item.replace('-', "");
            compact.len() == 32
                && compact.bytes().all(|b| b.is_ascii_hexdigit())
                && (item.len() == 32 || (item.len() == 36 && [8, 13, 18, 23].iter().all(|i| item.as_bytes()[*i] == b'-')))
        }
        "sentry" => matches!(item.split('/').collect::<Vec<_>>().as_slice(), [org,project,issue] if part(org) && part(project) && key(issue)),
        "linear" => key(item),
        "supabase" => item
            .strip_prefix("development:")
            .is_some_and(|id| id.len() == 20 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
        _ => cloud::valid(provider, item),
    }
}

/// A project-scoped provider has a single destination for OAuth and MCP.
pub(super) fn endpoint(provider: &str, base: &str, resources: &[String]) -> Option<String> {
    match provider {
        "neon" => {
            let [project] = resources else { return None };
            if !valid(provider, project) {
                return None;
            }
            Some(format!("{base}?readonly=true&projectId={project}&category=projects"))
        }
        "supabase" => {
            let [project] = resources else { return None };
            let project = project.strip_prefix("development:")?;
            Some(format!("{base}?project_ref={project}&read_only=true&features=database"))
        }
        "sentry" => {
            let (org_project, _) = resources.first()?.rsplit_once('/')?;
            if !resources.iter().all(|r| r.rsplit_once('/').is_some_and(|(path, _)| path == org_project)) {
                return None;
            }
            Some(format!("{base}/{org_project}"))
        }
        _ => Some(base.to_owned()),
    }
}

pub(super) fn input_name(provider: &str) -> &'static str {
    match provider {
        "stripe" => "invoice",
        "notion" => "page",
        "supabase" | "neon" => "project",
        "azure-cosmos-db" => "database",
        "google-bigquery" | "snowflake" | "databricks" => "table",
        "mongodb-atlas" | "confluent-cloud" => "cluster",
        _ => "issue",
    }
}

pub(super) fn args(provider: &str, id: &str) -> Option<Value> {
    if !valid(provider, id) {
        return None;
    }
    Some(match provider {
        "stripe" => json!({"invoice":id.strip_prefix("sandbox:")?}),
        "notion" | "linear" => json!({"id":id}),
        "sentry" => {
            let (org, rest) = id.split_once('/')?;
            let (_, issue) = rest.split_once('/')?;
            json!({"organizationSlug":org,"issueId":issue})
        }
        "supabase" => json!({"schemas":["public"],"verbose":true}),
        _ => return cloud::args(provider, id),
    })
}

pub(super) fn fits(tool: &Tool, fields: &[&str]) -> bool {
    if tool.input_schema["type"] != "object" {
        return false;
    }
    let Some(props) = tool.input_schema["properties"].as_object() else {
        return false;
    };
    if fields.iter().any(|k| {
        let t = match *k {
            "verbose" => "boolean",
            "schemas" => "array",
            _ => "string",
        };
        props.get(*k).is_none_or(|v| v["type"] != t)
    }) {
        return false;
    }
    tool.input_schema.get("required").is_none_or(|r| {
        r.as_array()
            .is_some_and(|names| names.iter().all(|n| n.as_str().is_some_and(|s| fields.contains(&s))))
    })
}

pub(super) fn clean(value: &Value, limit: usize) -> Option<String> {
    let s = value.as_str()?.trim();
    if s.is_empty() || s.contains(['<', '>']) || s.chars().any(|c| c.is_control() && !c.is_whitespace()) {
        return None;
    }
    Some(s.chars().take(limit).collect())
}

pub(super) fn project(provider: &str, id: &str, data: &Value) -> Option<Value> {
    Some(match provider {
        "stripe" => {
            if data["livemode"] != false || data["id"] != id.strip_prefix("sandbox:")? {
                return None;
            }
            let status = data["status"].as_str()?;
            let currency = data["currency"].as_str()?;
            if !matches!(status, "draft" | "open" | "paid" | "void" | "uncollectible")
                || currency.len() != 3
                || !currency.bytes().all(|c| c.is_ascii_alphabetic())
            {
                return None;
            }
            json!({"status":status,"amount_minor":data["amount_due"].as_u64()?,"currency":currency.to_uppercase()})
        }
        "notion" => {
            if data["id"].as_str()?.replace('-', "") != id.replace('-', "") || data["type"] != "page" {
                return None;
            }
            json!({"title":clean(&data["title"],200)?,"text":clean(&data["text"],2000)?})
        }
        "sentry" => {
            let (org, rest) = id.split_once('/')?;
            let (project, issue) = rest.split_once('/')?;
            if data["organizationSlug"] != org || data["projectSlug"] != project || data["issueId"] != issue {
                return None;
            }
            json!({"status":clean(&data["status"],50)?,"title":clean(&data["title"],200)?,"events":data["count"].as_u64()?})
        }
        "linear" => {
            if data["identifier"] != id {
                return None;
            }
            json!({"identifier":id,"status":clean(&data["status"],80)?})
        }
        "supabase" => {
            let mut tables = Vec::new();
            for table in data.get("tables").unwrap_or(data).as_array()?.iter().take(20) {
                let name = table["name"].as_str()?;
                let name = if let Some(n) = name.strip_prefix("public.") {
                    n
                } else if table["schema"] == "public" {
                    name
                } else {
                    return None;
                };
                if !part(name) {
                    return None;
                }
                let mut columns = Vec::new();
                for column in table["columns"].as_array()?.iter().take(40) {
                    let key = column["name"].as_str()?;
                    if !part(key) {
                        return None;
                    }
                    columns.push(key);
                }
                tables.push(json!({"name":name,"columns":columns}));
            }
            json!({"tables":tables})
        }
        _ => return cloud::project(provider, id, data),
    })
}
