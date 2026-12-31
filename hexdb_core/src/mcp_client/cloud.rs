//! Cloud metadata presets. All identifiers come from the administrator's list.
//! In particular, the two warehouse functions receive one name, never SQL.
use super::presets::{clean, part};
use reqwest::Url;
use serde_json::{json, Value};

const MAX_NAMES: usize = 100;

/// Only these presets have a tenant-specific address. Neither the model nor a
/// resource edit can change a credential's destination.
pub(super) fn tenant_domains(provider: &str) -> &'static [&'static str] {
    match provider {
        "azure-cosmos-db" => &["dbinference.azure.com"],
        "snowflake" => &["snowflakecomputing.com"],
        "databricks" => &["cloud.databricks.com", "azuredatabricks.net", "gcp.databricks.com"],
        _ => &[],
    }
}

fn label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(super) fn tenant_endpoint(provider: &str, address: &str) -> bool {
    let Ok(url) = Url::parse(address) else { return false };
    if url.scheme() != "https"
        || url.as_str() != address
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    let Some(tenant) = tenant_domains(provider)
        .iter()
        .find_map(|domain| host.strip_suffix(*domain)?.strip_suffix('.'))
    else {
        return false;
    };
    let labels = tenant.split('.').count();
    if !tenant.split('.').all(label) {
        return false;
    }
    match provider {
        "azure-cosmos-db" => labels == 2 && url.path() == "/mcp/cosmosdb",
        "snowflake" => {
            (1..=3).contains(&labels)
                && matches!(
                    url.path().split('/').collect::<Vec<_>>().as_slice(),
                    ["", "api", "v2", "databases", db, "schemas", schema, "mcp-servers", server]
                        if part(db) && part(schema) && part(server)
                )
        }
        "databricks" => (1..=2).contains(&labels) && url.path() == "/api/2.0/mcp/functions/main/hexdb/table_schema",
        _ => false,
    }
}

fn table(id: &str) -> Option<(&str, &str, &str)> {
    let (catalog, rest) = id.split_once('.')?;
    let (schema, table) = rest.split_once('.')?;
    (part(catalog) && part(schema) && part(table)).then_some((catalog, schema, table))
}

pub(super) fn valid(provider: &str, id: &str) -> bool {
    match provider {
        "azure-cosmos-db" => id.split('.').all(part) && id.len() <= 96,
        "google-bigquery" | "snowflake" | "databricks" => table(id).is_some(),
        "mongodb-atlas" => id
            .split_once('/')
            .is_some_and(|(project, name)| project.len() == 24 && project.bytes().all(|b| b.is_ascii_hexdigit()) && part(name)),
        "neon" => id.len() <= 60 && label(id),
        "confluent-cloud" => id
            .split_once('/')
            .is_some_and(|(env, cluster)| env.strip_prefix("env-").is_some_and(label) && cluster.strip_prefix("lkc-").is_some_and(label)),
        _ => false,
    }
}

pub(super) fn args(provider: &str, id: &str) -> Option<Value> {
    Some(match provider {
        "azure-cosmos-db" => json!({"database":id}),
        "google-bigquery" => {
            let (project, dataset, name) = table(id)?;
            json!({"projectId":project, "datasetId":dataset, "tableId":name})
        }
        "snowflake" | "databricks" => json!({"table_id":id}),
        "mongodb-atlas" => {
            let (project, name) = id.split_once('/')?;
            json!({"projectId":project, "clusterName":name})
        }
        "neon" => json!({"project_id":id}),
        "confluent-cloud" => {
            let (env, cluster) = id.split_once('/')?;
            json!({"environment_id":env, "cluster_id":cluster})
        }
        _ => return None,
    })
}

/// Return names only. No field descriptions, sample values or nested metadata.
fn names(items: &Value, property: &str) -> Option<(Vec<String>, bool)> {
    let items = items.as_array()?;
    let names = items
        .iter()
        .take(MAX_NAMES)
        .map(|v| {
            let name = v.get(property).unwrap_or(v).as_str()?;
            (!name.is_empty() && name.len() <= 300 && !name.contains(['<', '>']) && !name.chars().any(char::is_control)).then(|| name.to_string())
        })
        .collect::<Option<Vec<_>>>()?;
    Some((names, items.len() > MAX_NAMES))
}

fn columns(id: &str, items: &Value) -> Option<Value> {
    let (names, truncated) = names(items, "name")?;
    Some(json!({"table":id, "columns":names, "truncated":truncated}))
}

pub(super) fn project(provider: &str, id: &str, data: &Value) -> Option<Value> {
    Some(match provider {
        "azure-cosmos-db" => {
            if ["database", "databaseName", "database_name", "databaseId"]
                .iter()
                .any(|k| data.get(*k).is_some_and(|v| v != id))
            {
                return None;
            }
            let list = data.get("collections").or_else(|| data.get("containers")).unwrap_or(data);
            let (names, truncated) = names(list, "id")?;
            json!({"database":id, "containers":names, "truncated":truncated})
        }
        "google-bigquery" => {
            let (project, dataset, name) = table(id)?;
            let reference = &data["tableReference"];
            if reference["projectId"] != project || reference["datasetId"] != dataset || reference["tableId"] != name {
                return None;
            }
            return columns(id, &data["schema"]["fields"]);
        }
        "snowflake" | "databricks" => {
            // A managed function can return a JSON string instead of an object.
            let value = data.get("result").unwrap_or(data);
            let parsed: Value;
            let value = if let Some(s) = value.as_str() {
                parsed = serde_json::from_str(s).ok()?;
                &parsed
            } else {
                value
            };
            if value["table_id"] != id {
                return None;
            }
            return columns(id, &value["columns"]);
        }
        "mongodb-atlas" => {
            let (project, name) = id.split_once('/')?;
            // Atlas returns a cluster name and sends the project only in the request.
            if data["name"] != name || ["projectId", "groupId"].iter().any(|k| data.get(*k).is_some_and(|v| v != project)) {
                return None;
            }
            json!({"cluster":id, "state":clean(&data["state"], 48)?, "paused":data["paused"].as_bool()?,
                "version":clean(&data["mongoDBVersion"], 32)?})
        }
        "neon" => {
            let project = data.get("project").unwrap_or(data);
            if project["id"] != id {
                return None;
            }
            json!({"project":id, "name":clean(&project["name"], 128)?, "region":clean(&project["region_id"], 64)?,
                "postgres_version":project["pg_version"].as_u64()?})
        }
        "confluent-cloud" => {
            let (env, cluster) = id.split_once('/')?;
            let spec = &data["spec"];
            if data["id"] != cluster || spec["environment"]["id"] != env {
                return None;
            }
            json!({"cluster":id, "phase":clean(&data["status"]["phase"], 48)?,
                "cloud":clean(&spec["cloud"], 32)?, "region":clean(&spec["region"], 64)?})
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_client::{operations, presets, store::PROVIDERS};

    #[test]
    fn tenant_addresses_are_bound_to_the_provider_and_tool() {
        for (provider, endpoint) in [
            ("azure-cosmos-db", "https://demo.eastus.dbinference.azure.com/mcp/cosmosdb"),
            (
                "snowflake",
                "https://org-demo.snowflakecomputing.com/api/v2/databases/D/schemas/S/mcp-servers/M",
            ),
            (
                "databricks",
                "https://dbc-123.cloud.databricks.com/api/2.0/mcp/functions/main/hexdb/table_schema",
            ),
            (
                "databricks",
                "https://adb-123.4.azuredatabricks.net/api/2.0/mcp/functions/main/hexdb/table_schema",
            ),
            (
                "databricks",
                "https://123.4.gcp.databricks.com/api/2.0/mcp/functions/main/hexdb/table_schema",
            ),
        ] {
            assert!(tenant_endpoint(provider, endpoint));
            let host = Url::parse(endpoint).unwrap().host_str().unwrap().to_owned();
            for bad in [
                endpoint.replace("https:", "http:"),
                endpoint.replace(&host, &format!("user@{host}")),
                endpoint.replace(&host, &format!("{host}.example.org")),
                endpoint.replace(&host, &format!("{host}:444")),
                endpoint.replace(&host, "127.0.0.1"),
                format!("{endpoint}/extra"),
                format!("{endpoint}?next=other"),
                format!("{endpoint}#fragment"),
            ] {
                assert!(!tenant_endpoint(provider, &bad), "{bad}");
            }
            assert!(!tenant_endpoint("aws", endpoint));
        }
        assert!(!tenant_endpoint("databricks", "https://demo.cloud.databricks.com/api/2.0/mcp/sql"));
        assert!(!tenant_endpoint(
            "azure-cosmos-db",
            "https://demo.eastus.notdbinference.azure.com/mcp/cosmosdb"
        ));
        assert!(!tenant_endpoint(
            "snowflake",
            "https://demo.snowflakecomputing.com/api/v2/databases/D/schemas/S/mcp-servers/../X"
        ));
        for p in PROVIDERS {
            assert_eq!(p.endpoint.is_empty(), !p.tenant_domains().is_empty(), "{}", p.id);
            assert!(operations::for_provider(p.id).next().is_some());
        }
    }

    #[test]
    fn identifiers_cannot_supply_queries_or_select_unrelated_results() {
        for (provider, invalid, approved, other) in [
            ("azure-cosmos-db", "db/items", "inventory", json!({"database":"private","containers":[]})),
            (
                "google-bigquery",
                "p.d.*",
                "p.d.t",
                json!({"tableReference":{"projectId":"other","datasetId":"d","tableId":"t"},"schema":{"fields":[]}}),
            ),
            (
                "snowflake",
                "DB.PUBLIC.T;SELECT",
                "DB.PUBLIC.T",
                json!({"table_id":"DB.PUBLIC.U","columns":["id"]}),
            ),
            (
                "databricks",
                "../../sql",
                "main.data.t",
                json!({"table_id":"other.data.t","columns":["id"]}),
            ),
            (
                "mongodb-atlas",
                "p/cluster",
                "0123456789abcdef01234567/one",
                json!({"name":"two","state":"IDLE","paused":false,"mongoDBVersion":"8.0"}),
            ),
            (
                "neon",
                "sample&readonly=false",
                "example",
                json!({"id":"other","name":"Other","region_id":"east","pg_version":17}),
            ),
            (
                "confluent-cloud",
                "env-x/anything",
                "env-x/lkc-y",
                json!({"id":"lkc-y","spec":{"environment":{"id":"env-z"},"cloud":"AWS","region":"east"},"status":{"phase":"UP"}}),
            ),
        ] {
            assert!(!valid(provider, invalid));
            assert!(valid(provider, approved));
            assert!(project(provider, approved, &other).is_none());
            let op = operations::for_provider(provider).next().unwrap();
            assert!(!op.usable(&[]));
            let input = json!({(presets::input_name(provider)):approved});
            assert!(op.prepare(&input, "", &[]).is_err());
            assert!(op.prepare(&input, "", &[approved.into()]).is_ok());
        }
        assert!(presets::endpoint("neon", "https://mcp.neon.tech/mcp", &["one".into(), "two".into()]).is_none());
        assert_eq!(
            presets::endpoint("neon", "https://mcp.neon.tech/mcp", &["one".into()]).unwrap(),
            "https://mcp.neon.tech/mcp?readonly=true&projectId=one&category=projects"
        );
    }

    #[test]
    fn metadata_lists_are_bounded_and_bad_shapes_fail_closed() {
        let reply = json!({"table_id":"db.public.orders", "columns":vec!["column"; MAX_NAMES+1]});
        let kept = project("snowflake", "db.public.orders", &reply).unwrap();
        assert_eq!(kept["columns"].as_array().unwrap().len(), MAX_NAMES);
        assert_eq!(kept["truncated"], true);
        assert!(project("azure-cosmos-db", "inventory", &json!({"containers":[{"items":["secret"]}]})).is_none());
        assert!(project("databricks", "main.data.orders", &json!({"result":"unverified text"})).is_none());
    }
}
