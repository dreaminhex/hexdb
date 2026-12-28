//! Explicit per-tool approval for Custom. A single identifier from the
//! administrator's list goes out. Only named scalar fields come back.
use super::{
    operations::{fingerprint, Prepared, Projected},
    read::Approval,
    Tool,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub argument: String,
    pub values: Vec<String>,
    pub fields: Vec<String>,
}

fn identifier(s: &str) -> bool {
    (1..=45).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphabetic()
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        && !matches!(
            s.to_ascii_lowercase().as_str(),
            "constructor" | "prototype" | "password" | "secret" | "authorization" | "token" | "query" | "sql" | "url" | "script" | "command"
        )
}

fn name(s: &str) -> bool {
    identifier(s) && ["get_", "read_", "lookup_", "fetch_", "list_"].iter().any(|p| s.starts_with(p))
}

fn parameter(tool: &Tool) -> Option<&str> {
    if !name(&tool.name) || !tool.says_read_only || tool.input_schema["type"] != "object" {
        return None;
    }
    let props = tool.input_schema["properties"].as_object()?;
    let (key, value) = props.iter().next()?;
    if props.len() != 1 || !identifier(key) || value["type"] != "string" || tool.input_schema["required"] != json!([key]) {
        return None;
    }
    Some(key)
}

impl Policy {
    pub(super) fn valid(&self, tool: &str) -> bool {
        name(tool)
            && identifier(&self.argument)
            && (1..=50).contains(&self.values.len())
            && (1..=12).contains(&self.fields.len())
            && self.values.iter().all(|s| super::presets::part(s) && super::operations::safe_arguments(s))
            && self.fields.iter().all(|f| identifier(f))
    }

    pub(super) fn fits(&self, tool: &Tool) -> bool {
        parameter(tool) == Some(self.argument.as_str())
    }

    pub(super) fn prepare(&self, input: &Value) -> Result<Prepared, String> {
        let given = input
            .as_object()
            .filter(|v| v.len() == 1)
            .and_then(|v| v.get(&self.argument))
            .and_then(Value::as_str);
        let value = self.values.iter().find(|s| Some(s.as_str()) == given).ok_or("Choose one approved resource.")?;
        Ok(Prepared {
            resource: Some(value.clone()),
            arguments: Map::from_iter([(self.argument.clone(), json!(value))]),
        })
    }

    pub(super) fn project(&self, data: &Value) -> Option<Projected> {
        let mut out = Map::new();
        for field in &self.fields {
            let Some(value) = data.get(field) else { continue };
            match value {
                Value::Bool(_) | Value::Number(_) => (),
                Value::String(s) if s.len() <= 1024 && !s.contains(['<', '>']) && !s.chars().any(char::is_control) => (),
                _ => return None,
            }
            out.insert(field.clone(), value.clone());
        }
        (!out.is_empty()).then_some(Projected {
            content: Value::Object(out),
            links: Vec::new(),
        })
    }
}

pub(super) fn discover(tools: &[Tool], approvals: &[Approval]) -> Vec<Value> {
    let mut rows = Vec::new();
    for tool in tools {
        if !name(&tool.name) {
            continue;
        }
        let id = format!("custom.{}", tool.name);
        let approval = approvals.iter().find(|a| a.id == id);
        let print = fingerprint(tool);
        let arg = parameter(tool);
        let state = match approval {
            _ if arg.is_none() => "incompatible",
            None => "new",
            Some(a) if a.fingerprint == print && a.policy.as_ref().is_some_and(|p| p.fits(tool)) => "approved",
            Some(_) => "changed",
        };
        rows.push(json!({"id":id,"title":tool.name,"tool":tool.name,"state":state,"fingerprint":print,"argument":arg,"says_read_only":tool.says_read_only}));
    }
    for a in approvals {
        if !rows.iter().any(|r| r["id"] == a.id) {
            rows.push(json!({"id":a.id,"title":a.id,"tool":a.id.strip_prefix("custom."),"state":"missing","fingerprint":null}));
        }
    }
    rows
}
