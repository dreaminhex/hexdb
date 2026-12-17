// HexDB Core Filters
//
// A small JSON filter language shared by the REST and GraphQL APIs. A filter is
// a JSON object; every condition in it must hold.
//
//   { "status": "draft" }                         equality (shorthand for $eq)
//   { "views": { "$gte": 10, "$lt": 100 } }        operators on one field
//   { "author.name": "Ada" }                       dotted paths into objects
//   { "tags": "rust" }                             arrays match if any element matches
//   { "$or": [ { "a": 1 }, { "b": 2 } ] }           logical operators: $and, $or, $not
//
// Operators may be written with `$` or `_` (`$gte` or `_gte`); GraphQL
// literals need the `_` form because `$` marks variables there.
//
// Field operators: $eq, $ne, $gt, $gte, $lt, $lte, $in, $nin, $exists,
// $contains (substring, or array element), $startsWith, $endsWith, $not.
// `id` refers to the document ID. A null $eq also matches a missing field.
//
// Full-text search: { "$text": "rust database" } matches documents containing
// every word (case-insensitive, whole words). It searches the fields of the
// tessellation's text index, or every string field when there is none; a text
// index makes it fast.

use crate::{document::Document, engine::EngineError};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::cmp::Ordering;

/// A parsed filter.
#[derive(Debug, Clone, PartialEq)]
pub struct Filter(pub(crate) Node);

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Field { path: Vec<String>, ops: Vec<Op> },
    /// Every term must appear as a word in `fields` (all string fields when
    /// `None`). Terms come from `query` through the analyzer (the standard
    /// one until the tessellation's text index supplies its own).
    Text { query: String, terms: Vec<String>, fields: Option<Vec<Vec<String>>>, analyzer: Option<Box<crate::analysis::Analyzer>> },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Op {
    Eq(Value),
    Ne(Value),
    Cmp(Ordering, bool, Value), // (direction, inclusive, value): $gt = (Greater, false)
    In(Vec<Value>),
    Nin(Vec<Value>),
    Exists(bool),
    Contains(Value),
    StartsWith(String),
    EndsWith(String),
    Not(Vec<Op>),
}

/// One end of a range: the value, and whether it's included.
pub(crate) type Bound<'a> = (&'a Value, bool);

/// One sort key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortKey {
    pub field: String,
    #[serde(default)]
    pub descending: bool,
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    EngineError::Invalid(format!("filter: {}", message.into())).into()
}

impl Filter {
    /// A filter that matches every document.
    pub fn all() -> Filter {
        Filter(Node::And(Vec::new()))
    }

    /// A lower and an upper bound (value, inclusive) every match has at `path`, from range
    /// conditions the whole filter requires (top-level `$gt`, `$gte`, `$lt`, `$lte`).
    pub(crate) fn range_on(&self, path: &str) -> (Option<Bound<'_>>, Option<Bound<'_>>) {
        fn conjuncts<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
            match node {
                Node::And(nodes) => nodes.iter().for_each(|n| conjuncts(n, out)),
                node => out.push(node),
            }
        }
        let mut nodes = Vec::new();
        conjuncts(&self.0, &mut nodes);
        let (mut lower, mut upper) = (None, None);
        for node in nodes {
            let Node::Field { path: p, ops } = node else { continue };
            if p.len() != path.split('.').count() || !p.iter().zip(path.split('.')).all(|(a, b)| a == b) {
                continue;
            }
            for op in ops {
                match op {
                    Op::Cmp(Ordering::Greater, inclusive, v) if lower.is_none() => lower = Some((v, *inclusive)),
                    Op::Cmp(Ordering::Less, inclusive, v) if upper.is_none() => upper = Some((v, *inclusive)),
                    _ => {}
                }
            }
        }
        (lower, upper)
    }

    /// A filter that matches no document.
    pub fn none() -> Filter {
        Filter(Node::Or(Vec::new()))
    }

    /// Both filters must match.
    pub fn and(a: Filter, b: Filter) -> Filter {
        match (a.is_empty(), b.is_empty()) {
            (true, _) => b,
            (_, true) => a,
            _ => Filter(Node::And(vec![a.0, b.0])),
        }
    }

    /// Any of the filters matches (none given: nothing matches).
    pub fn any(filters: Vec<Filter>) -> Filter {
        match filters.len() {
            1 => filters.into_iter().next().unwrap(),
            _ => Filter(Node::Or(filters.into_iter().map(|f| f.0).collect())),
        }
    }

    /// Every field path the filter tests, and whether it searches text in
    /// every string field (a `$text` without a text index's fields).
    pub fn referenced_paths(&self) -> (Vec<String>, bool) {
        fn walk(node: &Node, out: &mut Vec<String>, all_text: &mut bool) {
            match node {
                Node::And(nodes) | Node::Or(nodes) => nodes.iter().for_each(|n| walk(n, out, all_text)),
                Node::Not(inner) => walk(inner, out, all_text),
                Node::Field { path, .. } => out.push(path.join(".")),
                Node::Text { fields: Some(fields), .. } => out.extend(fields.iter().map(|p| p.join("."))),
                Node::Text { fields: None, .. } => *all_text = true,
            }
        }
        let (mut out, mut all_text) = (Vec::new(), false);
        walk(&self.0, &mut out, &mut all_text);
        (out, all_text)
    }

    /// Parse a filter. `null` and `{}` match every document.
    pub fn parse(value: &Value) -> Result<Filter> {
        match value {
            Value::Null => Ok(Filter::all()),
            Value::Object(map) => Ok(Filter(parse_object(map)?)),
            _ => Err(invalid("expected a JSON object.")),
        }
    }

    /// True if the document matches.
    pub fn matches(&self, doc: &Document) -> bool {
        let json = doc.to_api_json();
        eval(&self.0, &json)
    }

    /// True if a document in its API form (`{"id": ..., field: ...}`) matches.
    pub fn matches_json(&self, json: &Value) -> bool {
        eval(&self.0, json)
    }

    /// The filter with the values compared for equality (`$eq`, `$ne`,
    /// `$in`, `$nin`, plain values) replaced where `f` returns a new one for
    /// (field path, value).
    pub fn map_values(&self, f: &dyn Fn(&str, &Value) -> Option<Value>) -> Filter {
        fn op(o: &Op, path: &str, f: &dyn Fn(&str, &Value) -> Option<Value>) -> Op {
            let one = |v: &Value| f(path, v).unwrap_or_else(|| v.clone());
            match o {
                Op::Eq(v) => Op::Eq(one(v)),
                Op::Ne(v) => Op::Ne(one(v)),
                Op::In(vs) => Op::In(vs.iter().map(one).collect()),
                Op::Nin(vs) => Op::Nin(vs.iter().map(one).collect()),
                Op::Not(ops) => Op::Not(ops.iter().map(|o| op(o, path, f)).collect()),
                other => other.clone(),
            }
        }
        fn node(n: &Node, f: &dyn Fn(&str, &Value) -> Option<Value>) -> Node {
            match n {
                Node::And(nodes) => Node::And(nodes.iter().map(|n| node(n, f)).collect()),
                Node::Or(nodes) => Node::Or(nodes.iter().map(|n| node(n, f)).collect()),
                Node::Not(inner) => Node::Not(Box::new(node(inner, f))),
                Node::Field { path, ops } => {
                    let joined = path.join(".");
                    Node::Field { path: path.clone(), ops: ops.iter().map(|o| op(o, &joined, f)).collect() }
                }
                text @ Node::Text { .. } => text.clone(),
            }
        }
        Filter(node(&self.0, f))
    }

    /// True if the filter matches everything.
    pub fn is_empty(&self) -> bool {
        matches!(&self.0, Node::And(nodes) if nodes.is_empty())
    }

    /// What the filter asks of which fields, without the values (for the query advisor).
    pub fn shape(&self) -> crate::advisor::Shape {
        fn path(p: &[String]) -> String {
            p.join(".")
        }
        fn other(node: &Node, shape: &mut crate::advisor::Shape) {
            match node {
                Node::And(nodes) | Node::Or(nodes) => nodes.iter().for_each(|n| other(n, shape)),
                Node::Not(node) => other(node, shape),
                Node::Field { path: p, .. } => {
                    shape.other.insert(path(p));
                }
                Node::Text { .. } => shape.text = true,
            }
        }
        fn top(node: &Node, shape: &mut crate::advisor::Shape) {
            match node {
                Node::And(nodes) => nodes.iter().for_each(|n| top(n, shape)),
                Node::Field { path: p, ops } => {
                    for op in ops {
                        let set = match op {
                            Op::Eq(_) | Op::In(_) => &mut shape.equality,
                            Op::Cmp(..) | Op::StartsWith(_) => &mut shape.range,
                            _ => &mut shape.other,
                        };
                        set.insert(path(p));
                    }
                }
                Node::Text { .. } => shape.text = true,
                // Inside $or/$not no single index applies.
                Node::Or(_) | Node::Not(_) => other(node, shape),
            }
        }
        let mut shape = crate::advisor::Shape::default();
        top(&self.0, &mut shape);
        // A field both pinned and ranged counts as pinned.
        let equality = shape.equality.clone();
        shape.range.retain(|f| !equality.contains(f));
        shape
    }

    /// True if the filter uses `$text`.
    pub fn has_text(&self) -> bool {
        fn walk(node: &Node) -> bool {
            match node {
                Node::And(nodes) | Node::Or(nodes) => nodes.iter().any(walk),
                Node::Not(node) => walk(node),
                Node::Field { .. } => false,
                Node::Text { .. } => true,
            }
        }
        walk(&self.0)
    }

    /// Restrict `$text` conditions to these fields (a text index's fields),
    /// analyzed as the index analyzes them.
    pub fn with_text_index(&self, fields: &[String], analyzer: &crate::analysis::Analyzer) -> Filter {
        fn walk(node: &Node, fields: &[Vec<String>], analyzer: &crate::analysis::Analyzer) -> Node {
            match node {
                Node::And(nodes) => Node::And(nodes.iter().map(|n| walk(n, fields, analyzer)).collect()),
                Node::Or(nodes) => Node::Or(nodes.iter().map(|n| walk(n, fields, analyzer)).collect()),
                Node::Not(node) => Node::Not(Box::new(walk(node, fields, analyzer))),
                Node::Field { .. } => node.clone(),
                Node::Text { query, .. } => Node::Text {
                    query: query.clone(),
                    terms: analyzer.query_tokens(query),
                    fields: Some(fields.to_vec()),
                    analyzer: Some(Box::new(analyzer.clone())),
                },
            }
        }
        let paths: Vec<Vec<String>> = fields.iter().map(|f| f.split('.').map(String::from).collect()).collect();
        Filter(walk(&self.0, &paths, analyzer))
    }

    /// Restrict `$text` conditions to these fields, with the standard analyzer.
    pub fn with_text_fields(&self, fields: &[String]) -> Filter {
        self.with_text_index(fields, &crate::analysis::Analyzer::standard())
    }
}

/// Split text into lowercase words (runs of letters and digits).
pub fn tokenize(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase)
}

/// Every string in a JSON value (recursively), for full-text matching.
pub(crate) fn strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(s) => out.push(s),
        Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        Value::Object(map) => map.iter().filter(|(k, _)| k.as_str() != "id").for_each(|(_, v)| strings(v, out)),
        _ => {}
    }
}

/// Operators recognised with a `_` prefix as well as `$` (GraphQL literals
/// can't contain `$`, which marks variables there).
const OPERATORS: &[&str] = &[
    "and", "or", "not", "eq", "ne", "gt", "gte", "lt", "lte", "in", "nin", "exists", "contains", "startsWith", "endsWith",
    "text",
];

/// The canonical `$name` of an operator key, or `None` for a field name.
/// Every `$` key is an operator (unknown ones are rejected later); a `_` key is
/// an operator only if it names a known operator.
fn operator(key: &str) -> Option<String> {
    if let Some(name) = key.strip_prefix('$') {
        return Some(format!("${}", name));
    }
    key.strip_prefix('_')
        .filter(|name| OPERATORS.contains(name))
        .map(|name| format!("${}", name))
}

fn parse_object(map: &Map<String, Value>) -> Result<Node> {
    let mut nodes = Vec::with_capacity(map.len());
    for (key, value) in map {
        nodes.push(match operator(key).as_deref() {
            Some(op @ ("$and" | "$or")) => {
                let Value::Array(items) = value else {
                    return Err(invalid(format!("{} expects an array of filters.", key)));
                };
                let children = items
                    .iter()
                    .map(|item| match item {
                        Value::Object(m) => parse_object(m),
                        _ => Err(invalid(format!("{} expects an array of filters.", key))),
                    })
                    .collect::<Result<Vec<_>>>()?;
                if op == "$and" { Node::And(children) } else { Node::Or(children) }
            }
            Some("$not") => match value {
                Value::Object(m) => Node::Not(Box::new(parse_object(m)?)),
                _ => return Err(invalid(format!("{} expects a filter object.", key))),
            },
            Some("$text") => {
                let text = value.as_str().ok_or_else(|| invalid(format!("{} expects a string of words.", key)))?;
                let mut terms: Vec<String> = tokenize(text).collect();
                terms.sort();
                terms.dedup();
                if terms.is_empty() {
                    return Err(invalid(format!("{} needs at least one word.", key)));
                }
                Node::Text { query: text.to_string(), terms, fields: None, analyzer: None }
            }
            Some(_) => return Err(invalid(format!("unknown or misplaced operator {}.", key))),
            None => {
                if key.is_empty() || key.split('.').any(str::is_empty) {
                    return Err(invalid(format!("invalid field path '{}'.", key)));
                }
                Node::Field { path: key.split('.').map(String::from).collect(), ops: parse_ops(value)? }
            }
        });
    }
    Ok(if nodes.len() == 1 { nodes.pop().unwrap() } else { Node::And(nodes) })
}

/// Parse the condition for one field: a plain value (equality) or an object of operators.
fn parse_ops(value: &Value) -> Result<Vec<Op>> {
    let Value::Object(map) = value else { return Ok(vec![Op::Eq(value.clone())]) };
    let operators = map.keys().filter(|k| operator(k).is_some()).count();
    if operators == 0 {
        return Ok(vec![Op::Eq(value.clone())]); // object equality
    }
    if operators != map.len() {
        return Err(invalid("an object can't mix operators ($gt, _gt, ...) and fields."));
    }

    map.iter()
        .map(|(key, arg)| {
            let op = operator(key).unwrap_or_default();
            Ok(match op.as_str() {
                "$eq" => Op::Eq(arg.clone()),
                "$ne" => Op::Ne(arg.clone()),
                "$gt" => Op::Cmp(Ordering::Greater, false, arg.clone()),
                "$gte" => Op::Cmp(Ordering::Greater, true, arg.clone()),
                "$lt" => Op::Cmp(Ordering::Less, false, arg.clone()),
                "$lte" => Op::Cmp(Ordering::Less, true, arg.clone()),
                "$in" | "$nin" => {
                    let Value::Array(items) = arg else {
                        return Err(invalid(format!("{} expects an array.", key)));
                    };
                    if op == "$in" { Op::In(items.clone()) } else { Op::Nin(items.clone()) }
                }
                "$exists" => Op::Exists(arg.as_bool().ok_or_else(|| invalid(format!("{} expects true or false.", key)))?),
                "$contains" => Op::Contains(arg.clone()),
                "$startsWith" | "$endsWith" => {
                    let s = arg.as_str().ok_or_else(|| invalid(format!("{} expects a string.", key)))?.to_string();
                    if op == "$startsWith" { Op::StartsWith(s) } else { Op::EndsWith(s) }
                }
                "$not" => Op::Not(parse_ops(arg)?),
                _ => return Err(invalid(format!("unknown operator {}.", key))),
            })
        })
        .collect()
}

/// Look up a dotted path. Arrays along the way fan out (any element may match).
pub(crate) fn resolve<'a>(json: &'a Value, path: &[String]) -> Vec<&'a Value> {
    let Some((first, rest)) = path.split_first() else { return vec![json] };
    match json {
        Value::Object(map) => map.get(first).map(|v| resolve(v, rest)).unwrap_or_default(),
        Value::Array(items) => items.iter().flat_map(|item| resolve(item, path)).collect(),
        _ => Vec::new(),
    }
}

fn eval(node: &Node, json: &Value) -> bool {
    match node {
        Node::And(nodes) => nodes.iter().all(|n| eval(n, json)),
        Node::Or(nodes) => nodes.iter().any(|n| eval(n, json)),
        Node::Not(node) => !eval(node, json),
        Node::Field { path, ops } => {
            let values = resolve(json, path);
            ops.iter().all(|op| eval_op(op, &values))
        }
        Node::Text { terms, fields, analyzer, .. } => {
            // A query of only ignored words (e.g. English stop words) matches nothing.
            if terms.is_empty() {
                return false;
            }
            let mut texts = Vec::new();
            match fields {
                Some(paths) => paths.iter().flat_map(|p| resolve(json, p)).for_each(|v| strings(v, &mut texts)),
                None => strings(json, &mut texts),
            }
            let words: std::collections::HashSet<String> = match analyzer {
                Some(analyzer) => texts.iter().flat_map(|t| analyzer.index_tokens(t)).collect(),
                None => texts.iter().flat_map(|t| tokenize(t)).collect(),
            };
            terms.iter().all(|t| words.contains(t))
        }
    }
}

/// Candidate values for comparison: each value, plus the elements of arrays.
fn candidates<'a>(values: &[&'a Value]) -> Vec<&'a Value> {
    let mut out = Vec::new();
    for v in values {
        out.push(*v);
        if let Value::Array(items) = v {
            out.extend(items.iter());
        }
    }
    out
}

fn eval_op(op: &Op, values: &[&Value]) -> bool {
    match op {
        Op::Eq(Value::Null) => values.is_empty() || values.iter().any(|v| v.is_null()),
        Op::Eq(expected) => candidates(values).iter().any(|v| json_eq(v, expected)),
        Op::Ne(expected) => !eval_op(&Op::Eq(expected.clone()), values),
        Op::Cmp(direction, inclusive, expected) => candidates(values).iter().any(|v| match compare(v, expected) {
            Some(Ordering::Equal) => *inclusive,
            Some(ord) => ord == *direction,
            None => false,
        }),
        Op::In(options) => options.iter().any(|o| eval_op(&Op::Eq(o.clone()), values)),
        Op::Nin(options) => !options.iter().any(|o| eval_op(&Op::Eq(o.clone()), values)),
        Op::Exists(should) => values.is_empty() != *should,
        Op::Contains(needle) => values.iter().any(|v| match (v, needle) {
            (Value::String(s), Value::String(n)) => s.contains(n.as_str()),
            (Value::Array(items), n) => items.iter().any(|item| json_eq(item, n)),
            _ => false,
        }),
        Op::StartsWith(prefix) => values.iter().any(|v| v.as_str().is_some_and(|s| s.starts_with(prefix.as_str()))),
        Op::EndsWith(suffix) => values.iter().any(|v| v.as_str().is_some_and(|s| s.ends_with(suffix.as_str()))),
        Op::Not(ops) => !ops.iter().all(|op| eval_op(op, values)),
    }
}

/// Equality that treats 1 and 1.0 as equal, and compares integers exactly
/// (9007199254740993 isn't 9007199254740992, as it would be as an f64).
fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => number_cmp(x, y) == Some(Ordering::Equal),
        _ => a == b,
    }
}

/// A JSON number exactly: an integer (any i64 or u64), or a float.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Exact {
    Int(i128),
    Float(f64),
}

impl Exact {
    /// The number, with whole floats that fit as integers (so 1.0 is 1).
    pub(crate) fn of(n: &serde_json::Number) -> Option<Exact> {
        if let Some(i) = n.as_i64() {
            return Some(Exact::Int(i as i128));
        }
        if let Some(u) = n.as_u64() {
            return Some(Exact::Int(u as i128));
        }
        let f = n.as_f64()?;
        Some(Exact::from_f64(f))
    }

    pub(crate) fn from_f64(f: f64) -> Exact {
        // Whole floats within i128 convert exactly; -0.0 becomes 0.
        if f.fract() == 0.0 && f.abs() < 1.7e38 {
            Exact::Int(f as i128)
        } else {
            Exact::Float(f)
        }
    }

    /// Total order: integers exactly, floats by value (NaN last), mixed exactly.
    pub(crate) fn cmp(&self, other: &Exact) -> Ordering {
        match (self, other) {
            (Exact::Int(a), Exact::Int(b)) => a.cmp(b),
            (Exact::Float(a), Exact::Float(b)) => a.total_cmp(b),
            (Exact::Int(i), Exact::Float(f)) => int_float_cmp(*i, *f),
            (Exact::Float(f), Exact::Int(i)) => int_float_cmp(*i, *f).reverse(),
        }
    }
}

/// An integer against a float that isn't whole (or is out of i128's range), exactly.
fn int_float_cmp(i: i128, f: f64) -> Ordering {
    if f.is_nan() {
        return Ordering::Less;
    }
    if f >= 1.7e38 {
        return Ordering::Less;
    }
    if f <= -1.7e38 {
        return Ordering::Greater;
    }
    // f isn't whole here, so i is never equal to it: compare with its floor.
    let floor = f.floor() as i128;
    if i <= floor {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

/// Compare two JSON numbers exactly (see [`Exact`]).
pub(crate) fn number_cmp(a: &serde_json::Number, b: &serde_json::Number) -> Option<Ordering> {
    let (a, b) = (Exact::of(a)?, Exact::of(b)?);
    if matches!(a, Exact::Float(f) if f.is_nan()) || matches!(b, Exact::Float(f) if f.is_nan()) {
        return None;
    }
    Some(a.cmp(&b))
}

/// Order two values of the same kind (numbers or strings). Mixed kinds don't compare.
pub(crate) fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => number_cmp(x, y),
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// Order documents by sort keys. Missing and null values sort first (last when descending).
/// The order [`sort_documents`] gives, for documents as the API renders them (with an
/// `id` field): by the sort keys, then by ID. Used to merge pages from several partitions.
pub fn compare_api_documents(a: &Value, b: &Value, keys: &[SortKey]) -> Ordering {
    for key in keys {
        let path: Vec<String> = key.field.split('.').map(String::from).collect();
        let (x, y) = (resolve(a, &path).first().map(|v| (*v).clone()), resolve(b, &path).first().map(|v| (*v).clone()));
        let ord = sort_order(x.as_ref(), y.as_ref());
        let ord = if key.descending { ord.reverse() } else { ord };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    // ULIDs in their text form sort as the IDs do.
    a["id"].as_str().unwrap_or_default().cmp(b["id"].as_str().unwrap_or_default())
}

/// Prepare field paths once for the entire fan-out. Resolve against the
/// already authorized API representation, including masked or absent fields.
pub fn api_order(keys: &[SortKey]) -> impl Fn(&Value, &Value) -> Ordering {
    let paths: Vec<_> = keys.iter().map(|k| {
        (k.field.split('.').map(String::from).collect::<Vec<_>>(), k.descending)
    }).collect();
    move |a, b| {
        for (path, descending) in &paths {
            let x = resolve(a, path).first().copied();
            let y = resolve(b, path).first().copied();
            let order = sort_order(x, y);
            if order != Ordering::Equal {
                return if *descending { order.reverse() } else { order };
            }
        }
        a["id"].as_str().unwrap_or_default().cmp(b["id"].as_str().unwrap_or_default())
    }
}

pub fn sort_documents(docs: &mut [Document], keys: &[SortKey]) {
    if keys.is_empty() {
        return;
    }
    let paths: Vec<Vec<String>> = keys.iter().map(|k| k.field.split('.').map(String::from).collect()).collect();
    let mut keyed: Vec<(Vec<Option<Value>>, Document)> = docs
        .iter()
        .map(|doc| {
            let json = doc.to_api_json();
            let values = paths.iter().map(|p| resolve(&json, p).first().map(|v| (*v).clone())).collect();
            (values, doc.clone())
        })
        .collect();

    keyed.sort_by(|(a, da), (b, db)| {
        for (i, key) in keys.iter().enumerate() {
            let ord = sort_order(a[i].as_ref(), b[i].as_ref());
            let ord = if key.descending { ord.reverse() } else { ord };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        da.id.cmp(&db.id)
    });

    for (slot, (_, doc)) in docs.iter_mut().zip(keyed) {
        *slot = doc;
    }
}

fn sort_rank(v: Option<&Value>) -> u8 {
    match v {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(_)) => 1,
        Some(Value::Number(_)) => 2,
        Some(Value::String(_)) => 3,
        Some(Value::Array(_)) => 4,
        Some(Value::Object(_)) => 5,
    }
}

pub(crate) fn sort_order(a: Option<&Value>, b: Option<&Value>) -> Ordering {
    let (ra, rb) = (sort_rank(a), sort_rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Some(x), Some(y)) => compare(x, y).unwrap_or(Ordering::Equal),
        _ => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::infer_fields_from_json;
    use serde_json::json;
    use ulid::Ulid;

    /// A random value or filter, up to `depth` levels, from the filter vocabulary.
    fn step(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    fn random_filter(x: &mut u64, depth: usize) -> Value {
        const OPS: &[&str] = &["$eq", "$ne", "$gt", "$gte", "$lt", "$lte", "$in", "$nin", "$exists", "$contains", "$startsWith", "$endsWith", "$not", "_gt", "$bogus"];
        const TOP: &[&str] = &["$and", "$or", "$not", "$text", "_or", "a", "a.b", "tags", "n", "", "$"];
        let leaf = |r: u64| match r % 9 {
            0 => json!(null),
            1 => json!(r % 100),
            2 => json!(-1.5),
            3 => json!("x"),
            4 => json!(true),
            5 => json!([1, "x", null]),
            6 => json!({}),
            7 => json!(f64::MAX),
            _ => json!("a.b.c"),
        };
        if depth == 0 {
            return leaf(step(x));
        }
        let mut map = serde_json::Map::new();
        for _ in 0..(step(x) % 4) {
            let key = TOP[(step(x) % TOP.len() as u64) as usize];
            let value = match step(x) % 4 {
                0 => leaf(step(x)),
                1 => Value::Array((0..step(x) % 3).map(|_| random_filter(x, depth - 1)).collect()),
                2 => {
                    let op = OPS[(step(x) % OPS.len() as u64) as usize];
                    json!({ op: random_filter(x, depth - 1) })
                }
                _ => random_filter(x, depth - 1),
            };
            map.insert(key.to_string(), value);
        }
        Value::Object(map)
    }

    #[test]
    fn fuzz_filters() {
        let docs = [doc(json!({ "a": { "b": 1 }, "n": 5, "tags": ["x", "y"] })), doc(json!({})), doc(json!({ "a": [1, { "b": "x" }], "n": null }))];
        let mut x = 0xF11_7E5u64;
        let mut parsed = 0;
        for _ in 0..20_000 {
            let value = random_filter(&mut x, 5);
            if let Ok(filter) = Filter::parse(&value) {
                parsed += 1;
                for d in &docs {
                    let _ = filter.matches(d);
                }
                let _ = (filter.shape(), filter.referenced_paths(), filter.has_text(), filter.is_empty());
            }
        }
        assert!(parsed > 2_000, "the generator makes valid filters too: {}", parsed);
    }

    fn doc(json: Value) -> Document {
        Document { id: Ulid::generate(), tessellation: "t".into(), data: infer_fields_from_json(&json), ttl: None }
    }

    fn check(filter: Value, document: &Document) -> bool {
        Filter::parse(&filter).unwrap().matches(document)
    }

    /// HDB-04: integers beyond f64's exact range compare exactly; 1 still equals 1.0.
    #[test]
    fn large_integers_compare_exactly() {
        let n = |v: serde_json::Value| v.as_number().cloned().unwrap();
        assert_eq!(number_cmp(&n(json!(9007199254740992u64)), &n(json!(9007199254740993u64))), Some(Ordering::Less));
        assert_eq!(number_cmp(&n(json!(1)), &n(json!(1.0))), Some(Ordering::Equal));
        assert_eq!(number_cmp(&n(json!(u64::MAX)), &n(json!(i64::MIN))), Some(Ordering::Greater));
        assert_eq!(number_cmp(&n(json!(2)), &n(json!(2.5))), Some(Ordering::Less));
        assert_eq!(number_cmp(&n(json!(3)), &n(json!(2.5))), Some(Ordering::Greater));
        assert_eq!(number_cmp(&n(json!(-3)), &n(json!(-2.5))), Some(Ordering::Less));
        assert_eq!(number_cmp(&n(json!(-2)), &n(json!(-2.5))), Some(Ordering::Greater));
        assert_eq!(number_cmp(&n(json!(0)), &n(json!(-0.0))), Some(Ordering::Equal));
        let f = Filter::parse(&json!({ "t": 9007199254740992u64 })).unwrap();
        assert!(!f.matches(&doc(json!({ "t": 9007199254740993u64 }))));
        assert!(f.matches(&doc(json!({ "t": 9007199254740992u64 }))));
        let range = Filter::parse(&json!({ "t": { "$gt": 9007199254740992u64 } })).unwrap();
        assert!(range.matches(&doc(json!({ "t": 9007199254740993u64 }))));
    }

    #[test]
    fn equality_and_operators() {
        let d = doc(json!({ "status": "draft", "views": 42, "ratio": 1.0, "tags": ["rust", "db"], "author": { "name": "Ada" } }));
        assert!(check(json!({}), &d));
        assert!(check(json!({ "status": "draft" }), &d));
        assert!(!check(json!({ "status": "live" }), &d));
        assert!(check(json!({ "views": { "$gte": 42, "$lt": 100 } }), &d));
        assert!(!check(json!({ "views": { "$gt": 42 } }), &d));
        assert!(check(json!({ "ratio": 1 }), &d), "1 equals 1.0");
        assert!(check(json!({ "tags": "rust" }), &d), "arrays match any element");
        assert!(check(json!({ "tags": { "$in": ["go", "db"] } }), &d));
        assert!(check(json!({ "tags": { "$nin": ["go"] } }), &d));
        assert!(check(json!({ "author.name": "Ada" }), &d));
        assert!(check(json!({ "author": { "name": "Ada" } }), &d), "object equality");
        assert!(check(json!({ "missing": null }), &d), "null matches missing");
        assert!(check(json!({ "missing": { "$exists": false }, "views": { "$exists": true } }), &d));
        assert!(check(json!({ "status": { "$contains": "raf", "$startsWith": "dr", "$endsWith": "ft" } }), &d));
        assert!(check(json!({ "views": { "$not": { "$gt": 100 } } }), &d));
        assert!(check(json!({ "$or": [{ "status": "live" }, { "views": 42 }] }), &d));
        assert!(!check(json!({ "$and": [{ "status": "draft" }, { "views": 1 }] }), &d));
        assert!(check(json!({ "$not": { "status": "live" } }), &d));
        assert!(check(json!({ "id": d.id.to_string() }), &d));
        assert!(check(json!({ "views": { "_gte": 42 }, "_or": [{ "status": "draft" }] }), &d), "underscore operators");
        assert!(!check(json!({ "author": { "_name": null } }), &d), "unknown _keys are fields");
        assert!(!check(json!({ "views": { "$gt": "a" } }), &d), "mixed types don't compare");
    }

    #[test]
    fn full_text() {
        let d = doc(json!({ "title": "Rust databases, explained", "body": { "text": "Tessellations & hexes" }, "tags": ["Storage"] }));
        assert!(check(json!({ "$text": "rust" }), &d));
        assert!(check(json!({ "_text": "DATABASES rust" }), &d), "case-insensitive, any order");
        assert!(check(json!({ "$text": "hexes storage" }), &d), "nested strings and arrays");
        assert!(!check(json!({ "$text": "rust python" }), &d), "every word must appear");
        assert!(!check(json!({ "$text": "data" }), &d), "whole words only");
        assert!(check(json!({ "$text": "rust", "tags": "Storage" }), &d));

        let only_title = Filter::parse(&json!({ "$text": "hexes" })).unwrap().with_text_fields(&["title".into()]);
        assert!(!only_title.matches(&d));
        let in_body = Filter::parse(&json!({ "$text": "hexes" })).unwrap().with_text_fields(&["body.text".into()]);
        assert!(in_body.matches(&d));
        assert!(Filter::parse(&json!({ "$text": " ,, " })).is_err());
        assert!(Filter::parse(&json!({ "$text": 5 })).is_err());
    }

    #[test]
    fn rejects_bad_filters() {
        for bad in [json!([1]), json!({ "$bogus": 1 }), json!({ "a": { "$gt": 1, "b": 2 } }), json!({ "$or": {} }), json!({ "a..b": 1 })] {
            assert!(Filter::parse(&bad).is_err(), "{} should be rejected", bad);
        }
    }

    #[test]
    fn sorts_by_keys() {
        let mut docs = vec![
            doc(json!({ "n": 2, "s": "b" })),
            doc(json!({ "n": 1, "s": "c" })),
            doc(json!({ "s": "a" })),
            doc(json!({ "n": 2, "s": "a" })),
        ];
        sort_documents(&mut docs, &[SortKey { field: "n".into(), descending: true }, SortKey { field: "s".into(), descending: false }]);
        let order: Vec<Value> = docs.iter().map(|d| d.data_json()).collect();
        assert_eq!(
            order,
            vec![json!({ "n": 2, "s": "a" }), json!({ "n": 2, "s": "b" }), json!({ "n": 1, "s": "c" }), json!({ "s": "a" })]
        );
    }
}
