// HexDB Core Access: row filters, hidden fields and field masks
//
// A role's grant covers whole tessellations; `restrictions` narrow it. Per
// tessellation (or "*" for every tessellation the role is granted on), a
// restriction has:
//
//   filter  the documents the role can see and write (the filter language),
//           with `{"$user": "login"}`, `{"$user": "id"}`, `{"$user": "email"}`
//           or `{"$user": "attributes.<name>"}` standing for the caller's
//           values, e.g. {"region": {"$user": "attributes.region"}}. A missing
//           attribute matches nothing (never everything).
//   hide    fields the role can't see (dotted paths), e.g. ["salary", "ssn"].
//   mask    fields the role sees masked, with at most the first 6 and last 4
//           characters left, e.g. {"card": {"show_last": 4}} reads as
//           "************1234" (PCI DSS 3.4). Like hidden fields, they can't
//           be queried on or written.
//   folders for files tessellations: the folders (and their subfolders) the
//           role's files must be in, e.g. ["/inbox/", "/shared/2026/"]. The
//           same as a filter on `path`; with a filter too, both must match.
//
// Restrictions belong to a role, and a role's permissions share them, so
// "upload only into /inbox/" is a role with `upload` restricted to that
// folder, granted beside a role that reads everything.
//
// A user may hold several grants that allow an action on a tessellation. If
// any of them is unrestricted, access is unrestricted. Otherwise the user sees
// the documents any of their filters allows (the filters are combined with
// $or). A grant's hidden and masked fields go with its filter: a document is
// shown as the grants whose filters include it show it, so a field is hidden
// in it only if every one of those grants hides it. A field every one of them
// hides or masks, and at least one masks, is masked, showing as many
// characters as the most revealing of those masks. A grant for other rows
// never uncovers a field in this one.
//
// Queries, sorts, groups, aggregates, SQL columns and detokenizing aren't
// about one document, so they treat a field as protected if it is protected
// in any document the caller may see: when the grants' filters differ, a
// field some grant protects stays protected unless a grant for every row (or
// for the very same rows) shows it.
//
// Reads: queries, counts and aggregations are narrowed to the filter;
// documents outside it read as not found; hidden fields are removed from
// every document returned (REST, GraphQL, SQL, the change feed, functions),
// and masked ones replaced. A query, sort, group or aggregate on a hidden or
// masked field is refused (otherwise values could be probed), and so is a
// `$text` search unless the text index covers no such field.
//
// Writes: a document must match the filter before (replace, patch, delete)
// and after (every write) the change; writes can't set or remove hidden or
// masked fields, and a full replace keeps their stored values.
//
// Managing a tessellation (indexes, schemas, deletion) needs an unrestricted
// grant. Administrators are never restricted. Restrictions apply to user
// tessellations only.
//
// The caller is known for the duration of an API request (and while a
// schedule or trigger runs as its owner) through a task-local, so the engine
// can apply restrictions at its caller-facing entry points without every
// internal lookup having to know about them.

use crate::{
    auth::{Action, Principal},
    document::Document,
    engine::EngineError,
    filter::Filter,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::{
    collections::BTreeMap,
    future::Future,
    sync::Arc,
};

tokio::task_local! {
    static CALLER: Arc<Principal>;
    static TRIGGER: String;
}

/// Run `f` as the work of trigger `name`: its writes record the trigger as
/// their origin and don't fire triggers themselves.
pub async fn as_trigger<F: Future>(name: String, f: F) -> F::Output {
    TRIGGER.scope(name, f).await
}

/// The trigger whose run this is, if any.
pub fn current_trigger() -> Option<String> {
    TRIGGER.try_with(|t| t.clone()).ok()
}

/// Run `f` with `principal` as the caller whose restrictions apply.
pub async fn as_caller<F: Future>(principal: Arc<Principal>, f: F) -> F::Output {
    CALLER.scope(principal, f).await
}

/// The caller of the current request, if any (none: internal work).
///
/// This fails open: work with no caller sees everything. The API's
/// authentication middleware runs every request's handler inside
/// `as_caller` (REST, gRPC, GraphQL, SQL and MCP all go through it), but a
/// task-local doesn't follow `tokio::spawn` or a response body polled after
/// the handler returns. So request work that spawns a task wraps it in
/// `as_caller` (A2A tasks, shares, triggers, functions), and live feeds and
/// streamed bodies check the principal they captured (`changes::render`,
/// stream subscriptions) or serve only what was authorized up front (file
/// chunks). Audited 2026-11-09.
pub fn caller() -> Option<Arc<Principal>> {
    CALLER.try_with(|p| p.clone()).ok()
}

/// One role's restriction on one tessellation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Restriction {
    /// The documents the role can see and write (none: every document).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    /// Fields the role can't see or change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hide: Vec<String>,
    /// Fields the role sees masked (`************1234`) and can't change or query on.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mask: BTreeMap<String, FieldMask>,
    /// Files tessellations: folders (with their subfolders) the role's files must be in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<String>,
}

/// How much of a masked field stays readable. The defaults mask every character.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldMask {
    /// Leading characters left as they are (at most 6, PCI DSS's limit for card numbers).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub show_first: u8,
    /// Trailing characters left as they are (at most 4, PCI DSS's limit for card numbers).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub show_last: u8,
}

fn is_zero(n: &u8) -> bool {
    *n == 0
}

impl FieldMask {
    pub const MAX_FIRST: u8 = 6;
    pub const MAX_LAST: u8 = 4;
    /// What a masked object, array or boolean reads as: no hint of its shape or size.
    const OPAQUE: &str = "********";
    /// Fewest characters left masked; a value too short for that is masked whole.
    const MIN_MASKED: usize = 4;

    /// The value as the role sees it: strings and numbers keep their length, with every character
    /// but the shown ones replaced by `*`. A value that would keep fewer than 4 characters masked is
    /// masked whole. Null stays null.
    pub fn apply(&self, value: &Value) -> Value {
        let text = match value {
            Value::Null => return Value::Null,
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => return Value::String(Self::OPAQUE.into()),
        };
        let chars: Vec<char> = text.chars().collect();
        let (first, last) = (self.show_first as usize, self.show_last as usize);
        let shown = if chars.len() < first + last + Self::MIN_MASKED { (0, 0) } else { (first, last) };
        let masked: String = chars
            .iter()
            .enumerate()
            .map(|(i, c)| if i < shown.0 || i >= chars.len() - shown.1 { *c } else { '*' })
            .collect();
        Value::String(masked)
    }

    /// The more revealing of two masks (a field masked by two grants shows what either allows).
    fn wider(self, other: FieldMask) -> FieldMask {
        FieldMask { show_first: self.show_first.max(other.show_first), show_last: self.show_last.max(other.show_last) }
    }

    /// The less revealing of two masks.
    fn narrower(self, other: FieldMask) -> FieldMask {
        FieldMask { show_first: self.show_first.min(other.show_first), show_last: self.show_last.min(other.show_last) }
    }
}

impl Restriction {
    /// Check a restriction when a role is saved.
    pub fn validate(&self, key: &str) -> Result<()> {
        if let Some(filter) = &self.filter {
            // Placeholders become sample values; the rest must parse.
            let sample = substitute_sample(filter);
            Filter::parse(&sample).map_err(|e| invalid(format!("restrictions.{}.filter: {:#}", key, e)))?;
        }
        let field = |path: &str| !(path.is_empty() || path.starts_with('.') || path.ends_with('.') || path == "id");
        for path in &self.hide {
            let path = path.trim();
            if !field(path) {
                return Err(invalid(format!("restrictions.{}.hide: '{}' isn't a field that can be hidden.", key, path)));
            }
        }
        for (path, mask) in &self.mask {
            let path = path.trim();
            if !field(path) {
                return Err(invalid(format!("restrictions.{}.mask: '{}' isn't a field that can be masked.", key, path)));
            }
            if self.hide.iter().any(|h| overlaps(h.trim(), path)) {
                return Err(invalid(format!("restrictions.{}.mask: '{}' is also hidden; give it one or the other.", key, path)));
            }
            if mask.show_first > FieldMask::MAX_FIRST || mask.show_last > FieldMask::MAX_LAST {
                return Err(invalid(format!(
                    "restrictions.{}.mask.{}: show at most the first {} and last {} characters.",
                    key,
                    path,
                    FieldMask::MAX_FIRST,
                    FieldMask::MAX_LAST
                )));
            }
        }
        for folder in &self.folders {
            crate::files::normalize_path(folder).map_err(|e| invalid(format!("restrictions.{}.folders: '{}': {:#}", key, folder, e)))?;
        }
        if self.filter.is_none() && self.hide.is_empty() && self.mask.is_empty() && self.folders.is_empty() {
            return Err(invalid(format!("restrictions.{}: give a filter, fields to hide or mask, folders, or a combination.", key)));
        }
        Ok(())
    }

    /// The row filter with `folders` folded in (none: every document).
    pub fn effective_filter(&self) -> Option<Value> {
        let folders: Option<Value> = (!self.folders.is_empty()).then(|| {
            let mut prefixes: Vec<Value> = self
                .folders
                .iter()
                // A folder that no longer normalizes matches nothing rather than everything.
                .map(|f| crate::files::normalize_path(f).unwrap_or_else(|_| "\u{0}".into()))
                .map(|f| serde_json::json!({ "path": { "$startsWith": f } }))
                .collect();
            if prefixes.len() == 1 {
                prefixes.remove(0)
            } else {
                serde_json::json!({ "$or": prefixes })
            }
        });
        match (&self.filter, folders) {
            (Some(filter), Some(folders)) => Some(serde_json::json!({ "$and": [filter, folders] })),
            (Some(filter), None) => Some(filter.clone()),
            (None, folders) => folders,
        }
    }
}

/// What a caller may see of one tessellation.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// Documents visible to the caller; `None` is every document.
    pub filter: Option<Filter>,
    /// Fields removed from what the caller sees: in every document when one set
    /// of protections covers every row; otherwise those hidden in any document
    /// the caller may see (what queries and SQL columns go by).
    pub hidden: Vec<String>,
    /// Fields the caller sees masked (likewise).
    pub masked: Vec<(String, FieldMask)>,
    /// When the caller's grants have different row filters, each grant's rows and
    /// protections: a document is shown as the grants whose rows include it show it.
    /// Empty when `hidden` and `masked` apply to every document.
    views: Vec<View>,
}

/// One grant's rows (`None`: every row) and the fields it hides (`None`) or masks.
#[derive(Debug, Clone)]
struct View {
    rows: Option<Filter>,
    fields: BTreeMap<String, Option<FieldMask>>,
}

impl Scope {
    /// No restriction.
    pub fn full() -> Scope {
        Scope::default()
    }

    pub fn is_full(&self) -> bool {
        self.filter.is_none() && !self.protects_fields()
    }

    /// True if some fields are hidden or masked.
    pub fn protects_fields(&self) -> bool {
        !self.hidden.is_empty() || !self.masked.is_empty()
    }

    /// Every field path the row filters test (the combined one's and each grant's), and
    /// whether one searches text in every string field. Deciding [`Self::allows`] and which
    /// protections apply ([`Self::for_document`]) needs no other field.
    pub fn referenced_paths(&self) -> (Vec<String>, bool) {
        let (mut out, mut all_text) = (Vec::new(), false);
        for filter in self.filter.iter().chain(self.views.iter().filter_map(|v| v.rows.as_ref())) {
            let (paths, all) = filter.referenced_paths();
            out.extend(paths);
            all_text |= all;
        }
        (out, all_text)
    }

    /// True if the caller may see (and write) this document.
    pub fn allows(&self, doc: &Document) -> bool {
        self.filter.as_ref().is_none_or(|f| f.matches(doc))
    }

    /// `filter` narrowed to what the caller may see.
    pub fn narrow(&self, filter: &Filter) -> Filter {
        match &self.filter {
            Some(own) => Filter::and(own.clone(), filter.clone()),
            None => filter.clone(),
        }
    }

    /// The protections that apply to one document (in its API form, or just its
    /// fields): those of the grants whose rows include it. A document no grant's
    /// rows include (the caller can't see it anyway) gets every protection.
    pub fn for_json(&self, json: &Value) -> Cow<'_, Scope> {
        if self.views.is_empty() {
            return Cow::Borrowed(self);
        }
        let matching: Vec<BTreeMap<String, Option<FieldMask>>> =
            self.views.iter().filter(|v| v.rows.as_ref().is_none_or(|f| f.matches_json(json))).map(|v| v.fields.clone()).collect();
        if matching.is_empty() {
            return Cow::Borrowed(self);
        }
        let (hidden, masked) = split(combine_protections(&matching));
        Cow::Owned(Scope { filter: self.filter.clone(), hidden, masked, views: Vec::new() })
    }

    /// The protections that apply to `doc` (those of the grants whose rows include it);
    /// the row filter is kept.
    pub fn for_document(&self, doc: &Document) -> Cow<'_, Scope> {
        if self.views.is_empty() {
            return Cow::Borrowed(self);
        }
        self.for_json(&doc.to_api_json())
    }

    /// The document as the caller sees it: hidden fields removed, masked ones masked.
    pub fn mask(&self, mut doc: Document) -> Document {
        if !self.protects_fields() {
            return doc;
        }
        let scope = self.for_document(&doc);
        if !scope.protects_fields() {
            return doc;
        }
        let mut json = doc.data_json();
        scope.apply(&mut json);
        doc.data = crate::document::infer_fields_from_json(&json);
        doc
    }

    /// A JSON document (as returned by the API, or just its fields) as the caller sees it.
    pub fn mask_json(&self, json: &mut Value) {
        if !self.protects_fields() {
            return;
        }
        let scope = self.for_json(json).into_owned();
        scope.apply(json);
    }

    /// Remove the hidden fields and mask the masked ones.
    fn apply(&self, json: &mut Value) {
        for path in &self.hidden {
            remove_path(json, path);
        }
        for (path, mask) in &self.masked {
            for_each_at(json, path, &mut |value| *value = mask.apply(value));
        }
    }

    /// The mask on a SQL column or field: its own, or one on a field around it.
    pub fn mask_of(&self, path: &str) -> Option<FieldMask> {
        self.masked.iter().filter(|(m, _)| is_within(path, m)).map(|(_, mask)| *mask).reduce(FieldMask::wider)
    }

    /// True if `path` is hidden or masked for the caller, itself or through a field around it.
    pub fn protects(&self, path: &str) -> bool {
        self.hidden.iter().chain(self.masked.iter().map(|(m, _)| m)).any(|p| is_within(path, p))
    }

    /// Hidden and masked fields together: what the caller can't query on or write.
    fn protected(&self) -> impl Iterator<Item = (&str, &'static str)> {
        self.hidden.iter().map(|h| (h.as_str(), "hidden from")).chain(self.masked.iter().map(|(m, _)| (m.as_str(), "masked for")))
    }

    /// Copy the hidden and masked fields' stored values from `old` into `doc`
    /// (a full replace by a caller who can't see them keeps them).
    pub fn restore_hidden(&self, doc: &mut Document, old: &Document) {
        if !self.protects_fields() {
            return;
        }
        let scope = self.for_document(old);
        let old_json = old.data_json();
        let mut json = doc.data_json();
        for (path, _) in scope.protected() {
            // A path through an array can't be put back element by element: the
            // whole top-level field is kept as stored (the caller can't change it).
            if crosses_array(&old_json, path) || crosses_array(&json, path) {
                let top = path.split('.').next().unwrap_or(path);
                remove_path(&mut json, top);
                if let Some(value) = old_json.get(top) {
                    set_path(&mut json, top, value.clone());
                }
                continue;
            }
            remove_path(&mut json, path);
            if let Some(value) = get_path(&old_json, path) {
                set_path(&mut json, path, value.clone());
            }
        }
        doc.data = crate::document::infer_fields_from_json(&json);
    }

    /// Refuse a write that sets or removes `fields` of a document, as the grants for its rows
    /// before the change (`None` for a new document) and after it (`after`, its fields) see them,
    /// or that moves the document to rows where a value protected before would show more.
    pub fn check_change<'a>(&self, before: Option<&Document>, after: &Value, fields: impl IntoIterator<Item = &'a str> + Clone) -> Result<()> {
        if !self.protects_fields() {
            return Ok(());
        }
        if let Some(before) = before {
            self.for_document(before).check_writable(fields.clone())?;
            self.check_transition(before, after)?;
        }
        self.for_json(after).check_writable(fields)
    }

    /// Refuse a write after which a value the caller couldn't see in full stays in the
    /// document but shows more: hidden before and not hidden after, or masked before and
    /// unprotected or masked less after. A write that moves a row from one grant's rows to
    /// another's (changing `tenant`, say) mustn't declassify what the first grant protects.
    pub fn check_transition(&self, before: &Document, after: &Value) -> Result<()> {
        if !self.protects_fields() {
            return Ok(());
        }
        let was = self.for_document(before);
        let now = self.for_json(after);
        if was.views.is_empty() && now.views.is_empty() && was.hidden == now.hidden && was.masked == now.masked {
            return Ok(());
        }
        let old = before.data_json();
        let refuse = |path: &str| -> Result<()> {
            Err(EngineError::Forbidden(format!("'{}' is protected for your role in this document, and this change would let your role see more of it.", path)).into())
        };
        // Paths through arrays count as reads do: a value anywhere at the path.
        for path in &was.hidden {
            if exists_at(&old, path) && exists_at(after, path) && !now.hidden.iter().any(|h| is_within(path, h)) {
                return refuse(path);
            }
        }
        for (path, mask) in &was.masked {
            if !exists_at(&old, path) || !exists_at(after, path) || now.hidden.iter().any(|h| is_within(path, h)) {
                continue;
            }
            let shown = now.mask_of(path);
            if shown.is_none_or(|m| m.show_first > mask.show_first || m.show_last > mask.show_last) {
                return refuse(path);
            }
        }
        Ok(())
    }

    /// Refuse a write that sets or removes a hidden or masked field.
    pub fn check_writable<'a>(&self, fields: impl IntoIterator<Item = &'a str>) -> Result<()> {
        for field in fields {
            if let Some(how) = self.touching(field) {
                return Err(EngineError::Forbidden(format!("'{}' is {} your role, so it can't be written.", field, how)).into());
            }
        }
        Ok(())
    }

    /// Refuse a full replace (`submitted`, the whole new document) of `old` that would change a
    /// hidden or masked field. A masked field sent back exactly as the caller was shown it counts
    /// as unchanged, so a document can be read, edited and written back; [`Scope::restore_hidden`]
    /// then keeps the stored value.
    pub fn check_replace(&self, submitted: &Value, old: Option<&Document>) -> Result<()> {
        if !self.protects_fields() {
            return Ok(());
        }
        let before = match old {
            Some(old) => self.for_document(old),
            None => Cow::Borrowed(self),
        };
        before.check_replace_as(submitted, old)?;
        if let Some(old) = old {
            // The new document keeps the protected values (see restore_hidden): they mustn't show more.
            let mut kept = Document { id: old.id, tessellation: old.tessellation.clone(), data: crate::document::infer_fields_from_json(submitted), ttl: old.ttl };
            before.restore_hidden(&mut kept, old);
            self.check_transition(old, &kept.data_json())?;
        }
        // Rows moving to other grants: fields those grants protect can't be set either
        // (beyond what the check above already allows, such as a masked value sent back).
        let after = self.for_json(submitted);
        if let Value::Object(map) = submitted {
            after.check_writable(map.keys().map(String::as_str).filter(|k| before.touching(k).is_none()))?;
        }
        Ok(())
    }

    fn check_replace_as(&self, submitted: &Value, old: Option<&Document>) -> Result<()> {
        if let Value::Object(map) = submitted {
            for key in map.keys() {
                if self.hidden.iter().any(|h| overlaps(h, key)) {
                    return Err(EngineError::Forbidden(format!("'{}' is hidden from your role, so it can't be written.", key)).into());
                }
            }
        }
        let old_json = old.map(|d| d.data_json());
        for (path, mask) in &self.masked {
            let refuse = || EngineError::Forbidden(format!("'{}' is masked for your role, so it can't be written.", path));
            if let Some(sent) = get_path(submitted, path) {
                let shown = old_json.as_ref().and_then(|o| get_path(o, path)).map(|v| mask.apply(v));
                if shown.as_ref() != Some(sent) {
                    return Err(refuse().into());
                }
            }
            // A parent that's no longer an object would drop the stored value.
            let parts: Vec<&str> = path.split('.').collect();
            for depth in 1..parts.len() {
                if get_path(submitted, &parts[..depth].join(".")).is_some_and(|v| !v.is_object()) {
                    return Err(refuse().into());
                }
            }
        }
        Ok(())
    }

    /// How `path` is protected ("hidden from", "masked for") if it is, or is inside or around such a field.
    fn touching(&self, path: &str) -> Option<&'static str> {
        self.protected().find(|(p, _)| overlaps(p, path)).map(|(_, how)| how)
    }

    /// Refuse a query, sort, group or aggregate that uses a hidden or masked field.
    pub fn check_fields<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
        if !self.protects_fields() {
            return Ok(());
        }
        for path in paths {
            if let Some(how) = self.touching(path) {
                return Err(EngineError::Forbidden(format!("'{}' is {} your role, so it can't be used in queries.", path, how)).into());
            }
        }
        Ok(())
    }
}

/// True if one dotted path is the other, or contains it.
fn overlaps(a: &str, b: &str) -> bool {
    a == b || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('.')) || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('.'))
}

/// True if `path` is `outer` or inside it.
pub(crate) fn is_within(path: &str, outer: &str) -> bool {
    path == outer || path.strip_prefix(outer).is_some_and(|rest| rest.starts_with('.'))
}

// Field paths in restrictions are dotted object keys; an array on the way
// applies the rest of the path to each of its elements (as queries do), so
// `contacts.ssn` covers `{"contacts": [{"ssn": ...}, ...]}`, nested arrays too.

/// Remove the field at `path` wherever it is, through arrays.
fn remove_path(json: &mut Value, path: &str) {
    fn walk(value: &mut Value, parts: &[&str]) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|item| walk(item, parts)),
            Value::Object(map) => match parts {
                [] => {}
                [last] => {
                    map.remove(*last);
                }
                [first, rest @ ..] => {
                    if let Some(next) = map.get_mut(*first) {
                        walk(next, rest);
                    }
                }
            },
            _ => {}
        }
    }
    let parts: Vec<&str> = path.split('.').collect();
    walk(json, &parts);
}

/// Call `f` on every value at `path`, through arrays.
pub(crate) fn for_each_at(json: &mut Value, path: &str, f: &mut dyn FnMut(&mut Value)) {
    fn walk(value: &mut Value, parts: &[&str], f: &mut dyn FnMut(&mut Value)) {
        match (value, parts) {
            (value, []) => f(value),
            (Value::Array(items), parts) => items.iter_mut().for_each(|item| walk(item, parts, f)),
            (Value::Object(map), [first, rest @ ..]) => {
                if let Some(next) = map.get_mut(*first) {
                    walk(next, rest, f);
                }
            }
            _ => {}
        }
    }
    let parts: Vec<&str> = path.split('.').collect();
    walk(json, &parts, f);
}

/// True if an array lies on the way to `path` (not counting the value at the end).
fn crosses_array(json: &Value, path: &str) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current = json;
    for part in &parts[..parts.len().saturating_sub(1)] {
        match current.get(part) {
            Some(Value::Array(_)) => return true,
            Some(next) => current = next,
            None => return false,
        }
    }
    false
}

/// True if a value is at `path` anywhere, through arrays (as reads remove and mask them).
fn exists_at(json: &Value, path: &str) -> bool {
    fn walk(value: &Value, parts: &[&str]) -> bool {
        match (value, parts) {
            (_, []) => true,
            (Value::Array(items), parts) => items.iter().any(|item| walk(item, parts)),
            (Value::Object(map), [first, rest @ ..]) => map.get(*first).is_some_and(|next| walk(next, rest)),
            _ => false,
        }
    }
    let parts: Vec<&str> = path.split('.').collect();
    walk(json, &parts)
}

fn get_path<'a>(json: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(json, |current, part| current.get(part))
}

fn set_path(json: &mut Value, path: &str, value: Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current = json;
    for (i, part) in parts.iter().enumerate() {
        let Value::Object(map) = current else { return };
        if i == parts.len() - 1 {
            map.insert(part.to_string(), value);
            return;
        }
        current = map.entry(part.to_string()).or_insert_with(|| Value::Object(Map::new()));
    }
}

/// The fields still protected when grants combine. The caller sees the union
/// of what each grant shows, so a field stays protected only if every grant
/// protects it, by its own entry or one for a field around it (a grant hiding
/// `profile` protects `profile.ssn`), and is masked if any of those grants
/// masks it (the more revealing mask wins). Every path some grant names is a
/// candidate; a grant hiding only `profile.ssn` doesn't protect `profile`.
fn combine_protections(per_grant: &[BTreeMap<String, Option<FieldMask>>]) -> BTreeMap<String, Option<FieldMask>> {
    let candidates: std::collections::BTreeSet<&String> = per_grant.iter().flat_map(|g| g.keys()).collect();
    let mut out = BTreeMap::new();
    for path in candidates {
        let mut combined: Option<Option<FieldMask>> = None;
        let mut every = true;
        for grant in per_grant {
            match treatment(grant, path) {
                None => {
                    every = false;
                    break;
                }
                Some(t) => {
                    combined = Some(match (combined, t) {
                        (None, t) => t,
                        // Masked by one grant, hidden by another: the caller sees it masked.
                        (Some(None), t) | (Some(t), None) => t,
                        (Some(Some(a)), Some(b)) => Some(a.wider(b)),
                    });
                }
            }
        }
        if every {
            if let Some(t) = combined {
                out.insert(path.clone(), t);
            }
        }
    }
    out
}

/// How one grant treats `path`: None if it shows it, Some(None) hidden, Some(Some(mask)) masked.
fn treatment(grant: &BTreeMap<String, Option<FieldMask>>, path: &str) -> Option<Option<FieldMask>> {
    let mut found: Option<Option<FieldMask>> = None;
    for mask in grant.iter().filter(|(p, _)| is_within(path, p)).map(|(_, m)| m) {
        found = Some(match (found, mask) {
            // Hidden anywhere around it: hidden.
            (Some(None), _) | (_, None) => None,
            (Some(Some(a)), Some(b)) => Some(a.wider(*b)),
            (None, Some(b)) => Some(*b),
        });
    }
    found
}

/// The fields protected in at least one document when grants with different
/// rows combine (`rows` is each grant's row filter as JSON, `None` for every
/// row). A grant's protection of a field is lifted only by a grant showing it
/// for every row or for the very same rows. Hidden by one such grant and masked
/// by another counts as hidden; two masks keep the less revealing one.
type GrantFields = (Option<Value>, Protections);
/// Fields a grant hides (`None`) or masks.
type Protections = BTreeMap<String, Option<FieldMask>>;
fn protected_anywhere(per_grant: &[GrantFields]) -> BTreeMap<String, Option<FieldMask>> {
    let candidates: std::collections::BTreeSet<&String> = per_grant.iter().flat_map(|(_, g)| g.keys()).collect();
    let mut out = BTreeMap::new();
    for path in candidates {
        let mut combined: Option<Option<FieldMask>> = None;
        for (rows, grant) in per_grant {
            let Some(t) = treatment(grant, path) else { continue };
            let lifted = per_grant.iter().any(|(other_rows, other)| (other_rows.is_none() || other_rows == rows) && treatment(other, path).is_none());
            if lifted {
                continue;
            }
            combined = Some(match (combined, t) {
                (None, t) => t,
                (Some(None), _) | (_, None) => None,
                (Some(Some(a)), Some(b)) => Some(a.narrower(b)),
            });
        }
        if let Some(t) = combined {
            out.insert(path.clone(), t);
        }
    }
    out
}

/// Protections split into hidden and masked fields.
fn split(protections: BTreeMap<String, Option<FieldMask>>) -> (Vec<String>, Vec<(String, FieldMask)>) {
    let (mut hidden, mut masked) = (Vec::new(), Vec::new());
    for (path, mask) in protections {
        match mask {
            None => hidden.push(path),
            Some(mask) => masked.push((path, mask)),
        }
    }
    (hidden, masked)
}

fn invalid(message: String) -> anyhow::Error {
    EngineError::Invalid(message).into()
}

/// Replace `{"$user": ...}` placeholders with the caller's values. `None` if
/// a value is missing (the restriction then matches nothing).
fn substitute(value: &Value, principal: &Principal) -> Option<Value> {
    Some(match value {
        Value::Object(map) if map.len() == 1 && map.contains_key("$user") => {
            let key = map["$user"].as_str()?;
            match key {
                "login" => Value::String(principal.login.clone()),
                "id" => Value::String(principal.user_id.clone()),
                "email" => Value::String(principal.email_address.clone()),
                other => {
                    let name = other.strip_prefix("attributes.")?;
                    let mut current = principal.attributes.get(name.split('.').next()?)?;
                    for part in name.split('.').skip(1) {
                        current = current.get(part)?;
                    }
                    if current.is_null() {
                        return None;
                    }
                    current.clone()
                }
            }
        }
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| Some((k.clone(), substitute(v, principal)?))).collect::<Option<Map<_, _>>>()?),
        Value::Array(items) => Value::Array(items.iter().map(|v| substitute(v, principal)).collect::<Option<Vec<_>>>()?),
        other => other.clone(),
    })
}

/// Placeholders replaced by a sample string, for validation.
fn substitute_sample(value: &Value) -> Value {
    match value {
        Value::Object(map) if map.len() == 1 && map.contains_key("$user") => Value::String("sample".into()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), substitute_sample(v))).collect()),
        Value::Array(items) => Value::Array(items.iter().map(substitute_sample).collect()),
        other => other.clone(),
    }
}

impl Principal {
    /// What this principal may see of `tessellation` for `action` (see the
    /// module comment). Grants that don't allow the action don't count; with
    /// none at all the scope is full, and the permission check refuses.
    pub fn scope(&self, tessellation: &str, action: Action) -> Scope {
        if self.is_admin() {
            return Scope::full();
        }
        let mut filters = Vec::new();
        let mut all_rows = false;
        // Each grant's rows (its filter as JSON and parsed, `None` for every row) and hidden
        // and masked fields; combined below by what each grant actually shows.
        let mut per_grant: Vec<(Option<Value>, Option<Filter>, Protections)> = Vec::new();
        let mut any = false;
        for grant in &self.grants {
            if !grant.permissions.contains(&action) || !grant.tessellations.iter().any(|t| t == "*" || t == tessellation) {
                continue;
            }
            any = true;
            let Some(restriction) = grant.restrictions.get(tessellation).or_else(|| grant.restrictions.get("*")) else {
                return Scope::full();
            };
            let (rows, filter) = match &restriction.effective_filter() {
                None => {
                    all_rows = true;
                    (None, None)
                }
                Some(filter) => match substitute(filter, self).map(|v| Filter::parse(&v).map(|f| (v, f))) {
                    Some(Ok((v, f))) => (Some(v), Some(f)),
                    // A missing attribute (or a filter that no longer parses) matches nothing.
                    _ => (Some(serde_json::json!({ "$none": filter })), Some(Filter::none())),
                },
            };
            if let Some(f) = &filter {
                filters.push(f.clone());
            }
            let fields: BTreeMap<String, Option<FieldMask>> = restriction
                .hide
                .iter()
                .map(|h| (h.trim().to_string(), None))
                .chain(restriction.mask.iter().map(|(m, mask)| (m.trim().to_string(), Some(*mask))))
                .collect();
            per_grant.push((rows, filter, fields));
        }
        if !any {
            return Scope::full();
        }
        let filter = if all_rows { None } else { Some(Filter::any(filters)) };
        // The same rows for every grant: one set of protections applies to every document.
        if per_grant.iter().all(|(rows, _, _)| *rows == per_grant[0].0) {
            let fields: Vec<_> = per_grant.into_iter().map(|(_, _, f)| f).collect();
            let (hidden, masked) = split(combine_protections(&fields));
            return Scope { filter, hidden, masked, views: Vec::new() };
        }
        let rows_and_fields: Vec<GrantFields> = per_grant.iter().map(|(rows, _, f)| (rows.clone(), f.clone())).collect();
        let (hidden, masked) = split(protected_anywhere(&rows_and_fields));
        let views = per_grant.into_iter().map(|(_, rows, fields)| View { rows, fields }).collect();
        Scope { filter, hidden, masked, views }
    }

    /// True if some grant allowing `action` on `tessellation` is unrestricted.
    pub fn unrestricted(&self, tessellation: &str, action: Action) -> bool {
        self.is_admin()
            || self.grants.iter().any(|g| {
                g.permissions.contains(&action)
                    && g.tessellations.iter().any(|t| t == "*" || t == tessellation)
                    && g.restrictions.get(tessellation).or_else(|| g.restrictions.get("*")).is_none()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Credential, RoleDefinitions, RoleRules};
    use crate::users::RoleGrant;
    use serde_json::json;

    fn principal(roles: Vec<(&str, Vec<Action>, Value)>, attributes: Value) -> Principal {
        let mut defs = RoleDefinitions::builtin();
        let mut grants = Vec::new();
        for (name, permissions, restrictions) in roles {
            defs.0.insert(name.into(), RoleRules { permissions, restrictions: serde_json::from_value(restrictions).unwrap() });
            grants.push(RoleGrant { name: name.into(), tessellations: vec!["orders".into(), "notes".into()] });
        }
        Principal::new("u1".into(), "ada".into(), "ada@example.com".into(), grants, Credential::ApiKey { key_id: "k".into() }, &defs)
            .with_attributes(attributes.as_object().cloned().unwrap_or_default())
    }

    fn doc(data: Value) -> Document {
        Document { id: ulid::Ulid::generate(), tessellation: "orders".into(), data: crate::document::infer_fields_from_json(&data), ttl: None }
    }

    #[test]
    fn filters_use_the_callers_attributes_and_combine_across_grants() {
        let p = principal(
            vec![("regional", vec![Action::Read], json!({ "orders": { "filter": { "region": { "$user": "attributes.region" } }, "hide": ["cost", "margin"] } }))],
            json!({ "region": "EU" }),
        );
        let scope = p.scope("orders", Action::Read);
        assert!(scope.allows(&doc(json!({ "region": "EU" }))));
        assert!(!scope.allows(&doc(json!({ "region": "US" }))));
        assert_eq!(scope.hidden, vec!["cost", "margin"]);
        let masked = scope.mask(doc(json!({ "region": "EU", "cost": 3, "total": 9 })));
        assert_eq!(masked.data_json(), json!({ "region": "EU", "total": 9 }));
        assert!(scope.check_fields(["total"]).is_ok());
        assert!(scope.check_fields(["cost.amount"]).is_err());
        // Other tessellations the role covers aren't restricted by an "orders" rule.
        assert!(p.scope("notes", Action::Read).is_full());

        // A second, broader grant: the union of rows, the intersection of hidden fields.
        let p = principal(
            vec![
                ("regional", vec![Action::Read], json!({ "*": { "filter": { "region": { "$user": "attributes.region" } }, "hide": ["cost", "margin"] } })),
                ("auditors", vec![Action::Read], json!({ "*": { "filter": { "flagged": true }, "hide": ["margin"] } })),
            ],
            json!({ "region": "EU" }),
        );
        let scope = p.scope("notes", Action::Read);
        assert!(scope.allows(&doc(json!({ "region": "US", "flagged": true }))));
        assert!(!scope.allows(&doc(json!({ "region": "US" }))));
        // Each grant's hidden fields go with its rows: cost shows only in flagged documents.
        let shown = |data: Value| scope.mask(doc(data)).data_json();
        assert_eq!(shown(json!({ "region": "EU", "cost": 3, "margin": 1 })), json!({ "region": "EU" }));
        assert_eq!(shown(json!({ "region": "US", "flagged": true, "cost": 3, "margin": 1 })), json!({ "region": "US", "flagged": true, "cost": 3 }));
        assert_eq!(shown(json!({ "region": "EU", "flagged": true, "cost": 3, "margin": 1 })), json!({ "region": "EU", "flagged": true, "cost": 3 }));
        // Queries span documents, so cost (hidden in some) can't be used in them.
        assert_eq!(scope.hidden, vec!["cost", "margin"]);
        assert!(scope.check_fields(["cost"]).is_err());
    }

    #[test]
    fn a_grant_for_other_rows_never_uncovers_a_field() {
        // review255_role_fields_are_scoped_to_rows_the_role_allows, at the scope level.
        let p = principal(
            vec![
                ("a-redacted", vec![Action::Read, Action::Write], json!({ "orders": { "filter": { "tenant": "A" }, "hide": ["secret"], "mask": { "card": { "show_last": 4 } } } })),
                ("b-full", vec![Action::Read, Action::Write], json!({ "orders": { "filter": { "tenant": "B" } } })),
            ],
            json!({}),
        );
        let scope = p.scope("orders", Action::Read);
        let a = doc(json!({ "tenant": "A", "secret": "s", "card": "4111111111111111" }));
        let b = doc(json!({ "tenant": "B", "secret": "s", "card": "4111111111111111" }));
        assert_eq!(scope.clone().mask(a.clone()).data_json(), json!({ "tenant": "A", "card": "************1111" }));
        assert_eq!(scope.clone().mask(b.clone()).data_json(), b.data_json());
        let mut api = a.to_api_json();
        scope.mask_json(&mut api);
        assert!(api.get("secret").is_none() && api["card"] == json!("************1111"));
        // Queries, sorts and aggregates can't probe the field through the other grant.
        assert!(scope.check_fields(["secret"]).is_err());
        assert!(scope.check_fields(["card"]).is_err());
        assert!(scope.protects("secret"));

        // Writes follow the document's rows: tenant B's secret is writable, tenant A's isn't,
        // and neither is a document moved from B into A with a secret.
        let write = p.scope("orders", Action::Write);
        assert!(write.check_change(Some(&b), &json!({ "tenant": "B", "secret": "x" }), ["secret"]).is_ok());
        assert!(write.check_change(Some(&a), &json!({ "tenant": "A", "secret": "x" }), ["secret"]).is_err());
        assert!(write.check_change(Some(&b), &json!({ "tenant": "A", "secret": "x" }), ["tenant", "secret"]).is_err());
        assert!(write.check_change(None, &json!({ "tenant": "A", "secret": "x" }), ["tenant", "secret"]).is_err());
        assert!(write.check_change(None, &json!({ "tenant": "B", "secret": "x" }), ["tenant", "secret"]).is_ok());
        assert!(write.check_replace(&json!({ "tenant": "A", "secret": "x" }), Some(&b)).is_err());
        assert!(write.check_replace(&json!({ "tenant": "B", "secret": "x" }), Some(&b)).is_ok());
        // H256-01: moving A's row to B (only `tenant` changes) would show its hidden secret: refused.
        assert!(write.check_change(Some(&a), &json!({ "tenant": "B", "secret": "s", "card": "4111111111111111" }), ["tenant"]).is_err());
        assert!(write.check_replace(&json!({ "tenant": "B", "card": "************1111" }), Some(&a)).is_err());
        // H257-01: the same through an array (`contacts.secret` in each element).
        let arr = doc(json!({ "tenant": "A", "contacts": [{ "secret": "s" }] }));
        let p2 = principal(
            vec![
                ("a-redacted", vec![Action::Read, Action::Write], json!({ "orders": { "filter": { "tenant": "A" }, "hide": ["contacts.secret"] } })),
                ("b-full", vec![Action::Read, Action::Write], json!({ "orders": { "filter": { "tenant": "B" } } })),
            ],
            json!({}),
        );
        let w2 = p2.scope("orders", Action::Write);
        assert!(w2.check_change(Some(&arr), &json!({ "tenant": "B", "contacts": [{ "secret": "s" }] }), ["tenant"]).is_err());
        assert!(w2.check_replace(&json!({ "tenant": "B", "contacts": [{}] }), Some(&arr)).is_err());
        assert!(w2.check_change(Some(&arr), &json!({ "tenant": "B", "contacts": [] }), ["tenant", "contacts"]).is_err(), "contacts is protected inside, so it can't be written");
        // A move that keeps the protection is fine, and so is one that drops the protected value.
        assert!(write.check_change(Some(&a), &json!({ "tenant": "A", "secret": "s", "card": "4111111111111111", "n": 1 }), ["n"]).is_ok());
        // A full replace of A keeps its hidden secret.
        let mut replaced = doc(json!({ "tenant": "A", "card": "************1111" }));
        write.restore_hidden(&mut replaced, &a);
        assert_eq!(replaced.data_json()["secret"], json!("s"));
    }

    #[test]
    fn grants_for_every_row_or_the_same_rows_still_combine_as_before() {
        // Three grants: two for tenant A (one hides, one shows `secret`), one for every row hiding `notes`.
        let p = principal(
            vec![
                ("a-hide", vec![Action::Read], json!({ "orders": { "filter": { "tenant": "A" }, "hide": ["secret", "notes"] } })),
                ("a-show", vec![Action::Read], json!({ "orders": { "filter": { "tenant": "A" }, "hide": ["notes"] } })),
                ("all", vec![Action::Read], json!({ "orders": { "hide": ["notes", "secret"] } })),
            ],
            json!({}),
        );
        let scope = p.scope("orders", Action::Read);
        // `secret` is shown for tenant A by a-show; hidden elsewhere by `all`.
        assert_eq!(scope.hidden, vec!["notes", "secret"]);
        let a = scope.mask(doc(json!({ "tenant": "A", "secret": 1, "notes": 2 })));
        assert_eq!(a.data_json(), json!({ "tenant": "A", "secret": 1 }));
        let c = scope.mask(doc(json!({ "tenant": "C", "secret": 1, "notes": 2 })));
        assert_eq!(c.data_json(), json!({ "tenant": "C" }));

        // Masked for one tenant's rows, hidden for another's: hidden for queries, as each grant says per document.
        let p = principal(
            vec![
                ("a", vec![Action::Read], json!({ "orders": { "filter": { "tenant": "A" }, "mask": { "card": { "show_last": 4 } } } })),
                ("b", vec![Action::Read], json!({ "orders": { "filter": { "tenant": "B" }, "hide": ["card"] } })),
            ],
            json!({}),
        );
        let scope = p.scope("orders", Action::Read);
        assert_eq!(scope.hidden, vec!["card"]);
        assert_eq!(scope.mask(doc(json!({ "tenant": "B", "card": "4111111111111111" }))).data_json(), json!({ "tenant": "B" }));
        assert_eq!(
            scope.mask(doc(json!({ "tenant": "A", "card": "4111111111111111", "items": [{ "card": 1 }] }))).data_json()["card"],
            json!("************1111")
        );
    }

    #[test]
    fn masks_keep_the_shown_characters_and_the_length() {
        let last4 = FieldMask { show_first: 0, show_last: 4 };
        assert_eq!(last4.apply(&json!("4111111111111111")), json!("************1111"));
        assert_eq!(FieldMask { show_first: 6, show_last: 4 }.apply(&json!("4111111111111111")), json!("411111******1111"));
        assert_eq!(FieldMask::default().apply(&json!("123-45-6789")), json!("***********"));
        assert_eq!(last4.apply(&json!("123456789")), json!("*****6789"));
        // Numbers become masked strings; too short to keep 4 characters masked, masked whole.
        assert_eq!(last4.apply(&json!(4111111111111111u64)), json!("************1111"));
        assert_eq!(last4.apply(&json!("1234567")), json!("*******"));
        assert_eq!(last4.apply(&json!("12345678")), json!("****5678"));
        // Objects, arrays and booleans don't reveal their shape; null stays null.
        assert_eq!(last4.apply(&json!({ "a": 1 })), json!("********"));
        assert_eq!(last4.apply(&json!(true)), json!("********"));
        assert_eq!(last4.apply(&Value::Null), Value::Null);
    }

    #[test]
    fn masked_fields_are_masked_on_read_and_refused_in_queries_and_writes() {
        let p = principal(
            vec![("clerk", vec![Action::Read, Action::Write], json!({ "orders": { "mask": { "card": { "show_last": 4 }, "billing.ssn": {} } } }))],
            json!({}),
        );
        let scope = p.scope("orders", Action::Read);
        let seen = scope.mask(doc(json!({ "card": "4111111111111111", "billing": { "ssn": "123456789", "zip": "02139" }, "total": 9 })));
        assert_eq!(seen.data_json(), json!({ "card": "************1111", "billing": { "ssn": "*********", "zip": "02139" }, "total": 9 }));
        assert!(scope.check_fields(["total", "billing.zip"]).is_ok());
        assert!(scope.check_fields(["card"]).is_err());
        assert!(scope.check_fields(["billing"]).is_err());
        let write = p.scope("orders", Action::Write);
        assert!(write.check_writable(["card"]).is_err());
        // A full replace keeps the stored value it couldn't see.
        let mut replaced = doc(json!({ "card": "************1111", "total": 10 }));
        write.restore_hidden(&mut replaced, &doc(json!({ "card": "4111111111111111", "total": 9 })));
        assert_eq!(replaced.data_json()["card"], json!("4111111111111111"));
    }

    #[test]
    fn grants_combine_hide_and_mask_toward_the_more_revealing() {
        let p = principal(
            vec![
                ("a", vec![Action::Read], json!({ "*": { "hide": ["card", "ssn"], "mask": { "phone": { "show_last": 2 } } } })),
                ("b", vec![Action::Read], json!({ "*": { "mask": { "card": { "show_last": 4 }, "phone": { "show_first": 3 } } } })),
            ],
            json!({}),
        );
        let scope = p.scope("orders", Action::Read);
        // ssn: hidden by one grant, visible to the other. card: hidden or masked, so masked. phone: both masks' characters.
        assert!(scope.hidden.is_empty());
        assert_eq!(
            scope.masked,
            vec![("card".to_string(), FieldMask { show_first: 0, show_last: 4 }), ("phone".to_string(), FieldMask { show_first: 3, show_last: 2 })]
        );
    }

    /// HDB-02: a hidden or masked path reaches into arrays (nested ones too).
    #[test]
    fn hidden_and_masked_fields_inside_arrays_are_protected() {
        let p = principal(vec![("r", vec![Action::Read], json!({ "*": { "hide": ["contacts.ssn"], "mask": { "contacts.phone": { "show_last": 2 }, "groups.members.card": { "show_last": 4 } } } }))], json!({}));
        let scope = p.scope("orders", Action::Read);
        let seen = scope
            .mask(doc(json!({
                "contacts": [{ "ssn": "synthetic-secret", "name": "Ada", "phone": "5551234" }, { "ssn": "another", "name": "Bo" }],
                "groups": [{ "members": [{ "card": "4111111111111111" }] }]
            })))
            .data_json();
        assert_eq!(seen["contacts"], json!([{ "name": "Ada", "phone": "*****34" }, { "name": "Bo" }]), "{}", seen);
        assert_eq!(seen["groups"][0]["members"][0]["card"], "************1111");
        assert!(scope.protects("contacts.ssn") && scope.protects("contacts.phone") && !scope.protects("contacts.name"));
    }

    /// HDB-03: grants combine by what each shows, so a field hidden by every
    /// grant (one through its parent) stays hidden.
    #[test]
    fn overlapping_parent_and_child_protections_stay_protected() {
        let p = principal(
            vec![("a", vec![Action::Read], json!({ "*": { "hide": ["profile"] } })), ("b", vec![Action::Read], json!({ "*": { "hide": ["profile.ssn"] } }))],
            json!({}),
        );
        let scope = p.scope("orders", Action::Read);
        let seen = scope.mask(doc(json!({ "profile": { "ssn": "synthetic-secret", "name": "Ada" }, "n": 1 }))).data_json();
        assert_eq!(seen, json!({ "profile": { "name": "Ada" }, "n": 1 }), "the union of the two views");
        // A parent masked by one grant and a child hidden by the other: the child is masked, not shown.
        let p = principal(
            vec![("a", vec![Action::Read], json!({ "*": { "mask": { "profile": { "show_last": 0 } } } })), ("b", vec![Action::Read], json!({ "*": { "hide": ["profile.ssn"] } }))],
            json!({}),
        );
        let scope = p.scope("orders", Action::Read);
        assert!(scope.protects("profile.ssn"));
        assert_ne!(scope.mask(doc(json!({ "profile": { "ssn": "synthetic-secret" } }))).data_json()["profile"]["ssn"], "synthetic-secret");
        // A grant that shows the field still wins.
        let p = principal(
            vec![("a", vec![Action::Read], json!({ "*": { "hide": ["profile"] } })), ("b", vec![Action::Read], json!({ "*": { "hide": ["n"] } }))],
            json!({}),
        );
        assert!(p.scope("orders", Action::Read).is_full() || !p.scope("orders", Action::Read).protects("profile.ssn"));
    }

    #[test]
    fn masks_are_validated() {
        let mask = |m: Value| Restriction { mask: serde_json::from_value(m).unwrap(), ..Default::default() };
        assert!(mask(json!({ "card": { "show_last": 4 } })).validate("orders").is_ok());
        assert!(mask(json!({ "card": { "show_last": 5 } })).validate("orders").is_err());
        assert!(mask(json!({ "card": { "show_first": 7 } })).validate("orders").is_err());
        assert!(mask(json!({ "id": {} })).validate("orders").is_err());
        let both = Restriction { hide: vec!["card".into()], ..mask(json!({ "card": {} })) };
        assert!(both.validate("orders").is_err());
        assert!(serde_json::from_value::<Restriction>(json!({ "mask": { "card": { "show_middle": 1 } } })).is_err());
    }

    #[test]
    fn a_missing_attribute_matches_nothing() {
        let p = principal(vec![("regional", vec![Action::Read], json!({ "*": { "filter": { "region": { "$user": "attributes.region" } } } }))], json!({}));
        let scope = p.scope("orders", Action::Read);
        assert!(!scope.allows(&doc(json!({ "region": null }))));
        assert!(!scope.allows(&doc(json!({}))));
    }

    #[test]
    fn an_unrestricted_grant_wins() {
        let p = principal(
            vec![
                ("regional", vec![Action::Read], json!({ "*": { "filter": { "region": "EU" } } })),
                ("everything", vec![Action::Read], json!({})),
            ],
            json!({}),
        );
        assert!(p.scope("orders", Action::Read).is_full());
        assert!(p.unrestricted("orders", Action::Read));
    }

    #[test]
    fn restrictions_are_validated() {
        assert!(Restriction { filter: Some(json!({ "owner": { "$user": "login" } })), hide: vec![], ..Default::default() }.validate("orders").is_ok());
        assert!(Restriction { filter: Some(json!({ "n": { "$bogus": 1 } })), hide: vec![], ..Default::default() }.validate("orders").is_err());
        assert!(Restriction { filter: None, hide: vec!["id".into()], ..Default::default() }.validate("orders").is_err());
        assert!(Restriction::default().validate("orders").is_err());
        assert!(Restriction { folders: vec!["inbox".into()], ..Default::default() }.validate("media").is_ok());
        assert!(Restriction { folders: vec!["/a/../b".into()], ..Default::default() }.validate("media").is_err());
    }

    #[test]
    fn folders_limit_files_to_a_subtree_per_action() {
        let p = principal(
            vec![
                ("uploader", vec![Action::Upload], json!({ "*": { "folders": ["/inbox", "/shared/2026/"] } })),
                ("everyone", vec![Action::Read], json!({})),
            ],
            json!({}),
        );
        let upload = p.scope("orders", Action::Upload);
        assert!(upload.allows(&doc(json!({ "path": "/inbox/" }))));
        assert!(upload.allows(&doc(json!({ "path": "/shared/2026/june/" }))));
        assert!(!upload.allows(&doc(json!({ "path": "/inboxes/" }))), "a folder, not a name prefix");
        assert!(!upload.allows(&doc(json!({ "path": "/" }))));
        assert!(p.scope("orders", Action::Read).is_full(), "reads aren't narrowed by the upload role");

        let both = Restriction { filter: Some(json!({ "tags": "public" })), folders: vec!["/pub/".into()], ..Default::default() };
        assert_eq!(both.effective_filter(), Some(json!({ "$and": [{ "tags": "public" }, { "path": { "$startsWith": "/pub/" } }] })));
    }
}
