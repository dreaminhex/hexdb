// HexDB Core SQL
//
// A read-only SQL dialect over tessellations, for tools that speak SQL (BI
// tools, the ODBC driver). A statement is parsed with sqlparser and translated
// into the query or aggregation the REST API already runs, so indexes, row
// filters and field masks apply exactly as they do there.
//
//   SELECT customer, COUNT(*) AS orders, SUM(total) AS spent
//   FROM orders
//   WHERE status IN ('paid', 'shipped') AND placed_at >= '2026-01-01'
//   GROUP BY customer
//   HAVING SUM(total) > 100
//   ORDER BY spent DESC
//   LIMIT 10
//
// Supported:
// - SELECT [DISTINCT] with *, fields (dotted paths into objects), literals,
//   and COUNT(*), COUNT(x), COUNT(DISTINCT x), SUM, AVG, MIN, MAX;
// - FROM one tessellation, with an optional alias; SELECT without FROM for
//   literals (`SELECT 1`);
// - WHERE: comparisons between a field and a value, AND, OR, NOT, IN,
//   BETWEEN, LIKE (exact, prefix, suffix or substring patterns),
//   IS [NOT] NULL, IS [NOT] TRUE/FALSE, and a bare boolean field;
// - GROUP BY fields, HAVING, ORDER BY (fields, aliases, aggregates or
//   positions), LIMIT, OFFSET, FETCH FIRST and TOP;
// - parameters: `?` (numbered in order of appearance) or `$1`, `$2`, ...
// - similarity search over a vector index: ORDER BY SIMILARITY(field, 'text')
//   DESC (or a vector, '[0.1, ...]' or a JSON array parameter) with a LIMIT
//   (offset + limit at most 100); SIMILARITY(...) in the SELECT list is the
//   score. It runs as `HexDBEngine::similar_documents`.
//
// Comparisons follow SQL's NULL rules: a comparison with NULL matches nothing,
// and `x <> 1`, `NOT x = 1` and `x NOT IN (...)` don't match documents where x
// is missing or null. Identifiers are case-sensitive, like HexDB field names.
//
// Statements this translation can't express (joins, subqueries, UNION /
// INTERSECT / EXCEPT, WITH, expressions over fields such as `total * 2` or
// `UPPER(name)`, comparing two fields, CASE, CAST and functions) run in the
// general executor (`exec.rs`).
//
// DELETE FROM t [AS a] [WHERE ...] runs as `POST /{t}/_delete`
// (`HexDBEngine::delete_where`): one atomic delete batch, with the cascade,
// that can be restored. Its WHERE is translated like a SELECT's, so it must be
// a filter (no subqueries, joins, expressions over fields); without a WHERE,
// or with one that's always true, the request must say `all`. USING,
// RETURNING, ORDER BY and LIMIT aren't supported. `SqlStatement::parse` accepts
// it; `SqlQuery::parse` (the read-only paths, such as the AI's tools) doesn't.
// Other statements (INSERT, UPDATE, DDL) aren't supported.

mod exec;
pub use exec::DEFAULT_SQL_MAX_ROWS;

use crate::{
    aggregate::{AggregateOp, AggregateSpec, Aggregation, MAX_GROUPS},
    engine::{DocumentQuery, EngineError, HexDBEngine},
    filter::{compare, Filter, SortKey},
};
use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Map, Number, Value};
use sqlparser::ast::{
    InTarget,
    self as ast, BinaryOperator, Distinct, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, LimitClause,
    ObjectName, OrderByKind, OrderBySort, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor,
    UnaryOperator,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};
use std::cmp::Ordering;
use std::collections::HashMap;

/// Rows per response unless the request asks for another page size.
pub const DEFAULT_SQL_PAGE_SIZE: usize = 1000;
/// Most rows one response may hold.
pub const MAX_SQL_PAGE_SIZE: usize = 10_000;
/// Longest statement accepted.
pub const MAX_SQL_LENGTH: usize = 100_000;

fn invalid(message: impl Into<String>) -> anyhow::Error {
    EngineError::Invalid(format!("sql: {}", message.into())).into()
}

fn unsupported(what: impl std::fmt::Display) -> anyhow::Error {
    invalid(format!("{} isn't supported.", what))
}

// ---------------------------------------------------------------------------
// Parsed statements
// ---------------------------------------------------------------------------

/// A translated SELECT statement, ready to run.
#[derive(Debug, Clone)]
pub struct SqlQuery {
    tessellation: Option<String>,
    body: Body,
    offset: usize,
    limit: Option<usize>,
}

#[derive(Debug, Clone)]
enum Body {
    /// SELECT without FROM: one row of literals.
    Constant(Vec<(String, Value)>),
    Documents {
        filter: Value,
        sort: Vec<SortKey>,
        columns: Vec<DocColumn>,
    },
    /// Run by the general executor.
    General(std::sync::Arc<exec::General>),
    /// ORDER BY SIMILARITY(...): the nearest documents of a vector index.
    Similar {
        filter: Value,
        field: String,
        by: Nearness,
        columns: Vec<DocColumn>,
    },
    Aggregate {
        filter: Value,
        group_by: Vec<String>,
        aggregates: Vec<AggregateSpec>,
        sort: Vec<SortKey>,
        /// Boxed: the condition and its text are large, and rare.
        having: Option<Box<(Having, String)>>,
        /// Output columns: a key of the aggregation's rows, or a literal.
        columns: Vec<(String, Source)>,
        /// Only COUNT(*) without GROUP BY or HAVING: answered by a count.
        count_only: bool,
        /// (SUM, COUNT of the same field): SQL's SUM of no values is NULL, not 0.
        sum_guards: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone)]
enum DocColumn {
    /// `*`: `id` and every field, in the order they first appear (without
    /// metadata such as `_schema` and `_expires_at`).
    All,
    Field { name: String, path: Vec<String> },
    Constant { name: String, value: Value },
}

/// What a similarity search compares with.
#[derive(Debug, Clone, PartialEq)]
enum Nearness {
    Text(String),
    Vector(Vec<f32>),
}

#[derive(Debug, Clone)]
enum Source {
    Key(String),
    Constant(Value),
}

/// A HAVING condition, evaluated per group with SQL's three-valued logic.
#[derive(Debug, Clone)]
enum Having {
    And(Vec<Having>),
    Or(Vec<Having>),
    Not(Box<Having>),
    Compare(Operand, BinaryOperator, Operand),
    IsNull(Operand),
    In(Operand, Vec<Value>),
    Constant(Option<bool>),
}

#[derive(Debug, Clone)]
enum Operand {
    Key(String),
    Value(Value),
}

/// A WHERE condition being translated: everything, nothing, or a filter.
enum Cond {
    All,
    Nothing,
    Filter(Value),
}

impl Cond {
    fn constant(value: Option<bool>) -> Cond {
        if value == Some(true) {
            Cond::All
        } else {
            Cond::Nothing
        }
    }

    fn combine(and: bool, parts: Vec<Cond>) -> Cond {
        let mut filters = Vec::new();
        for part in parts {
            match (part, and) {
                (Cond::All, true) | (Cond::Nothing, false) => {}
                (Cond::All, false) => return Cond::All,
                (Cond::Nothing, true) => return Cond::Nothing,
                (Cond::Filter(f), _) => {
                    let key = if and { "$and" } else { "$or" };
                    match f {
                        // Flatten nested groups of the same kind.
                        Value::Object(mut map) if map.len() == 1 && map.contains_key(key) => {
                            if let Some(Value::Array(items)) = map.remove(key) {
                                filters.extend(items);
                            }
                        }
                        other => filters.push(other),
                    }
                }
            }
        }
        match filters.len() {
            0 if and => Cond::All,
            0 => Cond::Nothing,
            1 => Cond::Filter(filters.pop().unwrap_or(Value::Null)),
            _ => Cond::Filter(json!({ (if and { "$and" } else { "$or" }): filters })),
        }
    }

    fn into_json(self) -> Value {
        match self {
            Cond::All => json!({}),
            Cond::Nothing => json!({ "$or": [] }),
            Cond::Filter(f) => f,
        }
    }
}

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

/// Statement parameters: `?` placeholders are numbered by where they appear.
struct Params<'a> {
    values: &'a [Value],
    /// (line, column) of each `?`, in order.
    positions: HashMap<(u64, u64), usize>,
    used: Vec<bool>,
}

impl<'a> Params<'a> {
    fn new(text: &str, values: &'a [Value]) -> Result<Params<'a>> {
        let tokens = Tokenizer::new(&GenericDialect {}, text).tokenize_with_location().map_err(|e| invalid(e.to_string()))?;
        let mut positions = HashMap::new();
        for token in tokens {
            if matches!(&token.token, Token::Placeholder(p) if p == "?") {
                let index = positions.len();
                positions.insert((token.span.start.line, token.span.start.column), index);
            }
        }
        Ok(Params { values, positions, used: vec![false; values.len()] })
    }

    fn get(&mut self, name: &str, at: (u64, u64)) -> Result<Value> {
        let index = if name == "?" {
            *self.positions.get(&at).ok_or_else(|| invalid("couldn't place a ? parameter."))?
        } else {
            let number: usize = name
                .strip_prefix('$')
                .and_then(|n| n.parse().ok())
                .filter(|n| *n >= 1)
                .ok_or_else(|| invalid(format!("unknown parameter {}: use ? or $1, $2, ...", name)))?;
            number - 1
        };
        let value = self
            .values
            .get(index)
            .ok_or_else(|| invalid(format!("parameter {} has no value: {} given.", index + 1, self.values.len())))?;
        self.used[index] = true;
        Ok(value.clone())
    }

    fn check_all_used(&self) -> Result<()> {
        match self.used.iter().position(|u| !u) {
            Some(i) => Err(invalid(format!("parameter {} isn't used by the statement.", i + 1))),
            None => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Translation
// ---------------------------------------------------------------------------

/// A translated DELETE: the delete by filter it runs as.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlDelete {
    pub tessellation: String,
    /// `{}` when there's no WHERE (or it's always true): the request must then say `all`.
    pub filter: Value,
}

impl SqlDelete {
    /// What it translated to, for the response.
    pub fn describe(&self) -> Value {
        json!({ "delete": self.tessellation, "filter": self.filter })
    }
}

/// A statement `POST /sql` runs: a query, or a delete.
#[derive(Debug, Clone)]
pub enum SqlStatement {
    Query(SqlQuery),
    Delete(SqlDelete),
    /// `EXPLAIN [ANALYZE] SELECT ...`: the plan, and with ANALYZE what each step did.
    Explain { query: SqlQuery, analyze: bool },
}

impl SqlStatement {
    /// Parse and translate one SELECT or DELETE statement.
    pub fn parse(text: &str, params: &[Value]) -> Result<SqlStatement> {
        match parse_one(text)? {
            Statement::Explain { statement, analyze, options, .. } => {
                // `EXPLAIN ANALYZE ...` or Postgres' `EXPLAIN (ANALYZE) ...`.
                let analyze = analyze || options.iter().flatten().any(|o| o.name.value.eq_ignore_ascii_case("analyze"));
                if !matches!(*statement, Statement::Query(_)) {
                    return Err(invalid("EXPLAIN works with SELECT statements."));
                }
                SqlQuery::translate(&statement, text, params).map(|query| SqlStatement::Explain { query, analyze })
            }
            Statement::Delete(delete) => {
                let mut translator = Translator { params: Params::new(text, params)?, table: None, alias: None };
                let translated = translator.delete(&delete)?;
                translator.params.check_all_used()?;
                Ok(SqlStatement::Delete(translated))
            }
            statement => SqlQuery::translate(&statement, text, params).map(SqlStatement::Query),
        }
    }
}

/// The one statement in `text`.
fn parse_one(text: &str) -> Result<Statement> {
    if text.len() > MAX_SQL_LENGTH {
        return Err(invalid(format!("the statement is longer than {} bytes.", MAX_SQL_LENGTH)));
    }
    let mut statements = Parser::parse_sql(&GenericDialect {}, text).map_err(|e| invalid(e.to_string()))?;
    match statements.len() {
        1 => Ok(statements.remove(0)),
        0 => Err(invalid("no statement given.")),
        _ => Err(invalid("send one statement at a time.")),
    }
}

impl SqlQuery {
    /// Parse and translate one SELECT statement. `params` fill its `?` / `$n` placeholders.
    pub fn parse(text: &str, params: &[Value]) -> Result<SqlQuery> {
        let statement = parse_one(text)?;
        if matches!(statement, Statement::Delete(_)) {
            return Err(invalid("only SELECT statements are supported here; DELETE runs through POST /sql."));
        }
        Self::translate(&statement, text, params)
    }

    fn translate(statement: &Statement, text: &str, params: &[Value]) -> Result<SqlQuery> {
        let Statement::Query(query) = statement else {
            return Err(invalid("only SELECT and DELETE statements are supported."));
        };
        let mut translator = Translator { params: Params::new(text, params)?, table: None, alias: None };
        let translated = translator.query(query).and_then(|q| translator.params.check_all_used().map(|_| q));
        match translated {
            Ok(q) => Ok(q),
            // Similarity search is the translation's alone: its reasons are the ones to report.
            Err(e) if query.to_string().to_ascii_lowercase().contains("similarity(") => Err(e),
            // What the translation can't express, the general executor runs.
            // It accepts everything the translation does, so its errors are the ones to report.
            Err(_) => {
                let general = exec::General::compile(query, Params::new(text, params)?)?;
                Ok(SqlQuery { tessellation: None, body: Body::General(std::sync::Arc::new(general)), offset: 0, limit: None })
            }
        }
    }

    /// Every tessellation the statement reads (none for SELECT without FROM).
    /// The caller's read permission must be checked on each.
    pub fn tessellations(&self) -> Vec<&str> {
        match &self.body {
            Body::General(g) => g.tables().iter().map(String::as_str).collect(),
            _ => self.tessellation.as_deref().into_iter().collect(),
        }
    }

    /// What the statement was translated into, for the response and for debugging.
    pub fn describe(&self) -> Value {
        let mut out = Map::new();
        if let Some(t) = &self.tessellation {
            out.insert("tessellation".into(), json!(t));
        }
        match &self.body {
            Body::General(g) => return g.describe(),
            Body::Constant(_) => {
                out.insert("constant".into(), json!(true));
            }
            Body::Documents { filter, sort, .. } => {
                out.insert("query".into(), json!({ "filter": filter, "sort": sort }));
            }
            Body::Similar { filter, field, by, .. } => {
                let near = match by {
                    Nearness::Text(t) => json!({ "field": field, "text": t }),
                    Nearness::Vector(v) => json!({ "field": field, "vector_dimensions": v.len() }),
                };
                out.insert("similar".into(), json!({ "filter": filter, "near": near }));
            }
            Body::Aggregate { filter, group_by, aggregates, sort, having, count_only, .. } => {
                if *count_only {
                    out.insert("count".into(), json!({ "filter": filter }));
                } else {
                    let aggregates: Map<String, Value> = aggregates
                        .iter()
                        .map(|a| (a.name.clone(), json!({ op_name(a.op): a.field.clone().unwrap_or_else(|| "*".into()) })))
                        .collect();
                    out.insert(
                        "aggregate".into(),
                        json!({ "filter": filter, "group_by": group_by, "aggregates": aggregates, "sort": sort }),
                    );
                    if let Some(h) = having {
                        out.insert("having".into(), json!(h.1));
                    }
                }
            }
        }
        if self.offset > 0 {
            out.insert("offset".into(), json!(self.offset));
        }
        if let Some(limit) = self.limit {
            out.insert("limit".into(), json!(limit));
        }
        Value::Object(out)
    }
}

fn op_name(op: AggregateOp) -> &'static str {
    match op {
        AggregateOp::Count => "$count",
        AggregateOp::CountDistinct => "$countDistinct",
        AggregateOp::Sum => "$sum",
        AggregateOp::Avg => "$avg",
        AggregateOp::Min => "$min",
        AggregateOp::Max => "$max",
    }
}

/// One SELECT list entry.
enum Item<'q> {
    Wildcard,
    Expr { expr: &'q Expr, name: String },
}

struct Translator<'a> {
    params: Params<'a>,
    table: Option<String>,
    alias: Option<String>,
}

impl<'a> Translator<'a> {
    /// The one table of a FROM, and its alias.
    fn set_table(&mut self, from: &ast::TableWithJoins) -> Result<()> {
        if !from.joins.is_empty() {
            return Err(unsupported("JOIN"));
        }
        let TableFactor::Table { name, alias, args, .. } = &from.relation else {
            return Err(unsupported("a subquery or table function in FROM"));
        };
        if args.is_some() {
            return Err(unsupported("a table function in FROM"));
        }
        self.table = Some(single_name(name)?);
        if let Some(alias) = alias {
            if !alias.columns.is_empty() {
                return Err(unsupported("column aliases on a table"));
            }
            self.alias = Some(alias.name.value.clone());
        }
        Ok(())
    }

    fn delete(&mut self, delete: &ast::Delete) -> Result<SqlDelete> {
        if !delete.tables.is_empty() {
            return Err(unsupported("deleting from several tables"));
        }
        if delete.using.is_some() {
            return Err(unsupported("DELETE ... USING (joins)"));
        }
        if delete.returning.is_some() || delete.output.is_some() {
            return Err(unsupported("RETURNING"));
        }
        if !delete.order_by.is_empty() || delete.limit.is_some() {
            return Err(unsupported("ORDER BY or LIMIT in DELETE"));
        }
        if !delete.optimizer_hints.is_empty() {
            return Err(unsupported("optimizer hints"));
        }
        let (ast::FromTable::WithFromKeyword(from) | ast::FromTable::WithoutKeyword(from)) = &delete.from;
        match from.as_slice() {
            [one] => self.set_table(one)?,
            _ => return Err(unsupported("deleting from several tables")),
        }
        let tessellation = self.table.clone().ok_or_else(|| invalid("DELETE needs a table."))?;
        let filter = match &delete.selection {
            Some(expr) => self
                .cond(expr, false)
                .map_err(|e| invalid(format!("DELETE's WHERE must compare fields with values, as a filter can ({:#}).", e)))?
                .into_json(),
            None => json!({}),
        };
        Filter::parse(&filter)?;
        Ok(SqlDelete { tessellation, filter })
    }

    fn query(&mut self, query: &ast::Query) -> Result<SqlQuery> {
        if query.with.is_some() {
            return Err(unsupported("WITH"));
        }
        if !query.locks.is_empty() || query.for_clause.is_some() || query.settings.is_some() || query.format_clause.is_some()
            || !query.pipe_operators.is_empty()
        {
            return Err(unsupported("that clause"));
        }
        let select = match query.body.as_ref() {
            SetExpr::Select(select) => select,
            SetExpr::SetOperation { op, .. } => return Err(unsupported(format!("{}", op).to_uppercase())),
            SetExpr::Query(_) => return Err(unsupported("a parenthesized query")),
            SetExpr::Values(_) => return Err(unsupported("VALUES")),
            other => return Err(unsupported(format!("'{}'", other))),
        };
        if select.flavor != ast::SelectFlavor::Standard {
            return Err(unsupported("FROM-first syntax"));
        }
        if select.into.is_some()
            || !select.lateral_views.is_empty()
            || select.prewhere.is_some()
            || !select.connect_by.is_empty()
            || !select.cluster_by.is_empty()
            || !select.distribute_by.is_empty()
            || !select.sort_by.is_empty()
            || !select.named_window.is_empty()
            || select.qualify.is_some()
            || select.value_table_mode.is_some()
            || select.exclude.is_some()
        {
            return Err(unsupported("that clause"));
        }

        // FROM
        match select.from.as_slice() {
            [] => {}
            [from] => self.set_table(from)?,
            _ => return Err(unsupported("more than one table in FROM (joins)")),
        }

        // LIMIT / OFFSET / FETCH / TOP
        let (mut limit, mut offset) = (None, 0);
        match &query.limit_clause {
            None => {}
            Some(LimitClause::LimitOffset { limit: l, offset: o, limit_by }) => {
                if !limit_by.is_empty() {
                    return Err(unsupported("LIMIT BY"));
                }
                if let Some(l) = l {
                    limit = self.count(l, "LIMIT")?;
                }
                if let Some(o) = o {
                    offset = self.count(&o.value, "OFFSET")?.unwrap_or(0);
                }
            }
            Some(LimitClause::OffsetCommaLimit { offset: o, limit: l }) => {
                offset = self.count(o, "OFFSET")?.unwrap_or(0);
                limit = self.count(l, "LIMIT")?;
            }
        }
        if let Some(fetch) = &query.fetch {
            if fetch.with_ties || fetch.percent {
                return Err(unsupported("FETCH ... WITH TIES or PERCENT"));
            }
            let n = match &fetch.quantity {
                Some(q) => self.count(q, "FETCH")?,
                None => Some(1),
            };
            limit = min_option(limit, n);
        }
        if let Some(top) = &select.top {
            if top.with_ties || top.percent {
                return Err(unsupported("TOP ... WITH TIES or PERCENT"));
            }
            let n = match &top.quantity {
                Some(ast::TopQuantity::Constant(n)) => Some(*n as usize),
                Some(ast::TopQuantity::Expr(e)) => self.count(e, "TOP")?,
                None => None,
            };
            limit = min_option(limit, n);
        }

        // SELECT list
        let mut items = Vec::new();
        for item in &select.projection {
            items.push(match item {
                SelectItem::Wildcard(options) => {
                    check_wildcard(options)?;
                    Item::Wildcard
                }
                SelectItem::QualifiedWildcard(kind, options) => {
                    check_wildcard(options)?;
                    let qualifier = match kind {
                        SelectItemQualifiedWildcardKind::ObjectName(name) => single_name(name)?,
                        SelectItemQualifiedWildcardKind::Expr(e) => e.to_string(),
                    };
                    if !self.is_table(&qualifier) {
                        return Err(invalid(format!("'{}' isn't the table in FROM.", qualifier)));
                    }
                    Item::Wildcard
                }
                SelectItem::UnnamedExpr(expr) => Item::Expr { expr, name: self.default_name(expr) },
                SelectItem::ExprWithAlias { expr, alias } => Item::Expr { expr, name: alias.value.clone() },
                SelectItem::ExprWithAliases { .. } => return Err(unsupported("several aliases for one column")),
            });
        }

        let Some(tessellation) = self.table.clone() else {
            return self.constant_select(select, query, &items, offset, limit);
        };

        let filter = match &select.selection {
            Some(expr) => self.cond(expr, false)?.into_json(),
            None => json!({}),
        };
        // Check the filter now, so a bad one is reported as a SQL error.
        Filter::parse(&filter)?;

        let group_exprs = match &select.group_by {
            GroupByExpr::All(_) => return Err(unsupported("GROUP BY ALL")),
            GroupByExpr::Expressions(exprs, modifiers) => {
                if !modifiers.is_empty() {
                    return Err(unsupported("GROUP BY modifiers (ROLLUP, CUBE, ...)"));
                }
                exprs.as_slice()
            }
        };
        let order_by: &[ast::OrderByExpr] = match &query.order_by {
            None => &[],
            Some(order) => {
                if order.interpolate.is_some() {
                    return Err(unsupported("INTERPOLATE"));
                }
                match &order.kind {
                    OrderByKind::All(_) => return Err(unsupported("ORDER BY ALL")),
                    OrderByKind::Expressions(exprs) => exprs,
                }
            }
        };
        let distinct = match &select.distinct {
            None | Some(Distinct::All) => false,
            Some(Distinct::Distinct) => true,
            Some(Distinct::On(_)) => return Err(unsupported("DISTINCT ON")),
        };

        let aggregated = distinct
            || !group_exprs.is_empty()
            || select.having.is_some()
            || items.iter().any(|i| matches!(i, Item::Expr { expr, .. } if has_aggregate(expr)))
            || order_by.iter().any(|o| has_aggregate(&o.expr));

        let similar = match order_by {
            [only] => self.similarity(&only.expr)?.map(|s| (s, order_direction(only))),
            _ => {
                if order_by.iter().any(|o| is_similarity(&o.expr)) {
                    return Err(invalid("ORDER BY SIMILARITY(...) must be the only sort key."));
                }
                None
            }
        };
        if let Some(((field, by), descending)) = similar {
            if !descending? {
                return Err(invalid("ORDER BY SIMILARITY(...) sorts best first: use DESC."));
            }
            if aggregated {
                return Err(invalid("SIMILARITY(...) can't be combined with GROUP BY, DISTINCT or aggregates."));
            }
            let k = limit.map(|l| l.saturating_add(offset));
            if !k.is_some_and(|k| (1..=crate::engine::MAX_SIMILAR).contains(&k)) {
                return Err(invalid(format!("ORDER BY SIMILARITY(...) needs a LIMIT, with OFFSET + LIMIT at most {}.", crate::engine::MAX_SIMILAR)));
            }
            let columns = self.similar_columns(&items, &field, &by)?;
            return Ok(SqlQuery { tessellation: Some(tessellation), body: Body::Similar { filter, field, by, columns }, offset, limit });
        }
        if items.iter().any(|i| matches!(i, Item::Expr { expr, .. } if is_similarity(expr))) {
            return Err(invalid("SIMILARITY(...) in the SELECT list needs ORDER BY the same SIMILARITY(...) DESC and a LIMIT."));
        }

        let body = if aggregated {
            self.aggregate_body(filter, &items, group_exprs, select.having.as_ref(), order_by, distinct)?
        } else {
            self.documents_body(filter, &items, order_by)?
        };
        Ok(SqlQuery { tessellation: Some(tessellation), body, offset, limit })
    }

    fn constant_select(
        &mut self,
        select: &ast::Select,
        query: &ast::Query,
        items: &[Item],
        offset: usize,
        limit: Option<usize>,
    ) -> Result<SqlQuery> {
        if select.selection.is_some() || select.having.is_some() || query.order_by.is_some() || select.distinct.is_some() {
            return Err(unsupported("WHERE, HAVING, ORDER BY or DISTINCT without FROM"));
        }
        if matches!(&select.group_by, GroupByExpr::Expressions(e, _) if !e.is_empty()) {
            return Err(unsupported("GROUP BY without FROM"));
        }
        let mut row = Vec::new();
        for item in items {
            let Item::Expr { expr, name } = item else {
                return Err(invalid("SELECT * needs a FROM clause."));
            };
            let value = self
                .literal(expr)?
                .ok_or_else(|| invalid(format!("'{}' needs a FROM clause; without one, SELECT only takes values.", expr)))?;
            row.push((name.clone(), value));
        }
        Ok(SqlQuery { tessellation: None, body: Body::Constant(row), offset, limit })
    }

    fn documents_body(&mut self, filter: Value, items: &[Item], order_by: &[ast::OrderByExpr]) -> Result<Body> {
        let mut columns = Vec::new();
        for item in items {
            columns.push(match item {
                Item::Wildcard => DocColumn::All,
                Item::Expr { expr, name } => {
                    if let Some(path) = self.field(expr)? {
                        DocColumn::Field { name: name.clone(), path: split(&path) }
                    } else if let Some(value) = self.literal(expr)? {
                        DocColumn::Constant { name: name.clone(), value }
                    } else {
                        return Err(select_error(expr));
                    }
                }
            });
        }
        let mut sort = Vec::new();
        for order in order_by {
            let descending = order_direction(order)?;
            let field = if let Some(position) = position(&order.expr, items.len())? {
                match &items[position] {
                    Item::Expr { expr, .. } => self.field(expr)?,
                    Item::Wildcard => None,
                }
            } else if let Some(c) = alias_of(&order.expr).and_then(|a| {
                columns.iter().find_map(|c| match c {
                    DocColumn::Field { name, path } if name == a => Some(path.join(".")),
                    _ => None,
                })
            }) {
                Some(c)
            } else {
                self.field(&order.expr)?
            };
            let field = field.ok_or_else(|| invalid(format!("can't sort by '{}': sort by a field.", order.expr)))?;
            sort.push(SortKey { field, descending });
        }
        Ok(Body::Documents { filter, sort, columns })
    }

    /// `SIMILARITY(field, 'text' | '[vector]' | ?)`: the field and what it's compared with.
    fn similarity(&mut self, expr: &Expr) -> Result<Option<(String, Nearness)>> {
        let Expr::Function(function) = expr else { return Ok(None) };
        if !function.name.to_string().eq_ignore_ascii_case("similarity") {
            return Ok(None);
        }
        let usage = || invalid("SIMILARITY takes a vector-indexed field and a text or vector: SIMILARITY(embedding, 'storage for edge devices').");
        let FunctionArguments::List(list) = &function.args else { return Err(usage()) };
        let args: Vec<&Expr> = list
            .args
            .iter()
            .map(|a| match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Ok(e),
                _ => Err(usage()),
            })
            .collect::<Result<_>>()?;
        let [field, by] = args.as_slice() else { return Err(usage()) };
        let field = self.field(field)?.ok_or_else(usage)?;
        let value = self.literal(by)?.ok_or_else(usage)?;
        let numbers = |items: &[Value]| -> Result<Vec<f32>> {
            items.iter().map(|v| v.as_f64().map(|f| f as f32)).collect::<Option<Vec<_>>>().ok_or_else(|| invalid("A SIMILARITY vector holds only numbers."))
        };
        let by = match value {
            Value::Array(items) => Nearness::Vector(numbers(&items)?),
            Value::String(s) if s.trim_start().starts_with('[') => {
                let items: Vec<Value> = serde_json::from_str(&s).map_err(|_| invalid("A SIMILARITY vector is written '[0.1, 0.2, ...]'."))?;
                Nearness::Vector(numbers(&items)?)
            }
            Value::String(s) if !s.trim().is_empty() => Nearness::Text(s),
            _ => return Err(usage()),
        };
        Ok(Some((field, by)))
    }

    /// Output columns of a similarity search: fields, literals, and the score.
    fn similar_columns(&mut self, items: &[Item], field: &str, by: &Nearness) -> Result<Vec<DocColumn>> {
        let mut columns = Vec::new();
        for item in items {
            columns.push(match item {
                Item::Wildcard => DocColumn::All,
                Item::Expr { expr, name } => {
                    if let Some((f, b)) = self.similarity(expr)? {
                        if f != field || b != *by {
                            return Err(invalid("SIMILARITY(...) in the SELECT list must match the one in ORDER BY."));
                        }
                        DocColumn::Field { name: name.clone(), path: vec!["_score".into()] }
                    } else if let Some(path) = self.field(expr)? {
                        DocColumn::Field { name: name.clone(), path: split(&path) }
                    } else if let Some(value) = self.literal(expr)? {
                        DocColumn::Constant { name: name.clone(), value }
                    } else {
                        return Err(select_error(expr));
                    }
                }
            });
        }
        Ok(columns)
    }

    #[allow(clippy::too_many_arguments)]
    fn aggregate_body(
        &mut self,
        filter: Value,
        items: &[Item],
        group_exprs: &[Expr],
        having: Option<&Expr>,
        order_by: &[ast::OrderByExpr],
        distinct: bool,
    ) -> Result<Body> {
        // GROUP BY fields: named directly, by a select alias, or by position.
        let mut group_by: Vec<String> = Vec::new();
        for expr in group_exprs {
            // A position, then a select alias (`address.city AS city ... GROUP BY city`), then a field.
            let target = if let Some(p) = position(expr, items.len())? {
                match &items[p] {
                    Item::Expr { expr, .. } => *expr,
                    Item::Wildcard => return Err(group_error(expr)),
                }
            } else {
                alias_of(expr).and_then(|a| find_item(items, a)).unwrap_or(expr)
            };
            let field = self.field(target)?.ok_or_else(|| group_error(expr))?;
            if !group_by.contains(&field) {
                group_by.push(field);
            }
        }
        if distinct {
            if !group_by.is_empty() {
                return Err(unsupported("SELECT DISTINCT with GROUP BY"));
            }
            for item in items {
                match item {
                    Item::Wildcard => return Err(unsupported("SELECT DISTINCT *")),
                    Item::Expr { expr, .. } => {
                        if has_aggregate(expr) {
                            return Err(unsupported("SELECT DISTINCT with aggregates"));
                        }
                        if let Some(field) = self.field(expr)? {
                            if !group_by.contains(&field) {
                                group_by.push(field);
                            }
                        }
                    }
                }
            }
        }

        let mut aggregates: Vec<AggregateSpec> = Vec::new();
        let mut columns = Vec::new();
        for item in items {
            let Item::Expr { expr, name } = item else {
                return Err(invalid("SELECT * can't be combined with GROUP BY or aggregates."));
            };
            let source = self.operand(expr, &group_by, &mut aggregates, items)?;
            columns.push((
                name.clone(),
                match source {
                    Operand::Key(k) => Source::Key(k),
                    Operand::Value(v) => Source::Constant(v),
                },
            ));
        }

        let having = match having {
            Some(expr) => Some(Box::new((self.having(expr, &group_by, &mut aggregates, items)?, expr.to_string()))),
            None => None,
        };

        let mut sort = Vec::new();
        for order in order_by {
            let descending = order_direction(order)?;
            let key = if let Some(p) = position(&order.expr, items.len())? {
                match &columns[p].1 {
                    Source::Key(k) => k.clone(),
                    Source::Constant(_) => continue, // sorting by a constant changes nothing
                }
            } else {
                match self.operand(&order.expr, &group_by, &mut aggregates, items)? {
                    Operand::Key(k) => k,
                    Operand::Value(_) => continue,
                }
            };
            sort.push(SortKey { field: key, descending });
        }

        let count_only = group_by.is_empty()
            && having.is_none()
            && !aggregates.is_empty()
            && aggregates.iter().all(|a| a.op == AggregateOp::Count && a.field.is_none());
        let mut sum_guards = Vec::new();
        for sum in aggregates.clone().iter().filter(|a| a.op == AggregateOp::Sum) {
            let count = match aggregates.iter().find(|a| a.op == AggregateOp::Count && a.field == sum.field) {
                Some(existing) => existing.name.clone(),
                None => {
                    let name = format!("$agg{}", aggregates.len());
                    aggregates.push(AggregateSpec { name: name.clone(), op: AggregateOp::Count, field: sum.field.clone() });
                    name
                }
            };
            sum_guards.push((sum.name.clone(), count));
        }
        // Validate names and sort keys the way the engine will.
        Aggregation::new(Filter::all(), group_by.clone(), aggregates.clone(), sort.clone(), 0, 0)?;
        Ok(Body::Aggregate { filter, group_by, aggregates, sort, having, columns, count_only, sum_guards })
    }

    /// A value in an aggregate query: a group field, an aggregate, a select alias, or a literal.
    fn operand(&mut self, expr: &Expr, group_by: &[String], aggregates: &mut Vec<AggregateSpec>, items: &[Item]) -> Result<Operand> {
        if let Expr::Nested(inner) = expr {
            return self.operand(inner, group_by, aggregates, items);
        }
        if let Expr::Function(function) = expr {
            if let Some(spec) = self.aggregate(function)? {
                let existing = aggregates.iter().find(|a| a.op == spec.0 && a.field == spec.1);
                let name = match existing {
                    Some(a) => a.name.clone(),
                    None => {
                        let name = format!("$agg{}", aggregates.len());
                        aggregates.push(AggregateSpec { name: name.clone(), op: spec.0, field: spec.1 });
                        name
                    }
                };
                return Ok(Operand::Key(name));
            }
        }
        if let Some(value) = self.literal(expr)? {
            return Ok(Operand::Value(value));
        }
        if let Some(field) = self.field(expr)? {
            if group_by.contains(&field) {
                return Ok(Operand::Key(field));
            }
            // An alias of another select item, unless it names a field itself.
            if let Some(item_expr) = alias_of(expr).and_then(|a| find_item(items, a)) {
                if !std::ptr::eq(item_expr, expr) {
                    return self.operand(item_expr, group_by, aggregates, items);
                }
            }
            return Err(invalid(format!("'{}' must appear in GROUP BY or be used in an aggregate function.", field)));
        }
        Err(invalid(format!(
            "'{}' isn't supported here: use fields from GROUP BY, aggregates (COUNT, SUM, AVG, MIN, MAX) and values.",
            expr
        )))
    }

    /// COUNT/SUM/AVG/MIN/MAX, as (operator, field); `None` for other functions.
    fn aggregate(&mut self, function: &ast::Function) -> Result<Option<(AggregateOp, Option<String>)>> {
        let name = single_name(&function.name)?.to_ascii_lowercase();
        let op = match name.as_str() {
            "count" => AggregateOp::Count,
            "sum" => AggregateOp::Sum,
            "avg" => AggregateOp::Avg,
            "min" => AggregateOp::Min,
            "max" => AggregateOp::Max,
            _ => return Ok(None),
        };
        if function.filter.is_some() || function.over.is_some() || !function.within_group.is_empty() || function.null_treatment.is_some() {
            return Err(unsupported(format!("FILTER, OVER or WITHIN GROUP on {}", name.to_uppercase())));
        }
        if !matches!(function.parameters, FunctionArguments::None) {
            return Err(unsupported(format!("parameters on {}", name.to_uppercase())));
        }
        let FunctionArguments::List(list) = &function.args else {
            return Err(invalid(format!("{} takes one argument.", name.to_uppercase())));
        };
        if !list.clauses.is_empty() {
            return Err(unsupported(format!("clauses inside {}", name.to_uppercase())));
        }
        let distinct = matches!(list.duplicate_treatment, Some(ast::DuplicateTreatment::Distinct));
        let [arg] = list.args.as_slice() else {
            return Err(invalid(format!("{} takes one argument.", name.to_uppercase())));
        };
        let FunctionArg::Unnamed(arg) = arg else {
            return Err(invalid(format!("{} takes one argument.", name.to_uppercase())));
        };
        let field = match arg {
            FunctionArgExpr::Wildcard if op == AggregateOp::Count && !distinct => None,
            FunctionArgExpr::Expr(expr) => match self.field(expr)? {
                Some(f) => Some(f),
                // COUNT(1) counts rows like COUNT(*).
                None if op == AggregateOp::Count && !distinct && matches!(self.literal(expr)?, Some(v) if !v.is_null()) => None,
                None => return Err(invalid(format!("{} takes a field: '{}' isn't one.", name.to_uppercase(), expr))),
            },
            _ => return Err(invalid(format!("{} takes a field.", name.to_uppercase()))),
        };
        let op = match (op, distinct) {
            (AggregateOp::Count, true) => AggregateOp::CountDistinct,
            (op, false) => op,
            (_, true) => return Err(unsupported(format!("DISTINCT inside {}", name.to_uppercase()))),
        };
        Ok(Some((op, field)))
    }

    fn having(&mut self, expr: &Expr, group_by: &[String], aggregates: &mut Vec<AggregateSpec>, items: &[Item]) -> Result<Having> {
        Ok(match expr {
            Expr::Nested(e) => self.having(e, group_by, aggregates, items)?,
            Expr::UnaryOp { op: UnaryOperator::Not, expr } => Having::Not(Box::new(self.having(expr, group_by, aggregates, items)?)),
            Expr::BinaryOp { left, op: op @ (BinaryOperator::And | BinaryOperator::Or), right } => {
                let parts = vec![self.having(left, group_by, aggregates, items)?, self.having(right, group_by, aggregates, items)?];
                if *op == BinaryOperator::And {
                    Having::And(parts)
                } else {
                    Having::Or(parts)
                }
            }
            Expr::BinaryOp { left, op, right } if comparison(op) => Having::Compare(
                self.operand(left, group_by, aggregates, items)?,
                op.clone(),
                self.operand(right, group_by, aggregates, items)?,
            ),
            Expr::IsNull(e) => Having::IsNull(self.operand(e, group_by, aggregates, items)?),
            Expr::IsNotNull(e) => Having::Not(Box::new(Having::IsNull(self.operand(e, group_by, aggregates, items)?))),
            Expr::In { expr, target: InTarget::List(list), negated, .. } => {
                let operand = self.operand(expr, group_by, aggregates, items)?;
                let values = list.iter().map(|e| self.value(e)).collect::<Result<Vec<_>>>()?;
                let test = Having::In(operand, values);
                if *negated {
                    Having::Not(Box::new(test))
                } else {
                    test
                }
            }
            Expr::Between { expr, negated, low, high } => {
                let test = Having::And(vec![
                    Having::Compare(self.operand(expr, group_by, aggregates, items)?, BinaryOperator::GtEq, Operand::Value(self.value(low)?)),
                    Having::Compare(self.operand(expr, group_by, aggregates, items)?, BinaryOperator::LtEq, Operand::Value(self.value(high)?)),
                ]);
                if *negated {
                    Having::Not(Box::new(test))
                } else {
                    test
                }
            }
            Expr::Value(_) => Having::Constant(match self.value(expr)? {
                Value::Bool(b) => Some(b),
                Value::Null => None,
                other => return Err(invalid(format!("HAVING {} isn't a condition.", other))),
            }),
            other => return Err(unsupported(format!("'{}' in HAVING", other))),
        })
    }

    // -- WHERE ---------------------------------------------------------------

    /// Translate a WHERE condition; `negated` pushes a NOT down to each comparison.
    fn cond(&mut self, expr: &Expr, negated: bool) -> Result<Cond> {
        Ok(match expr {
            Expr::Nested(e) => self.cond(e, negated)?,
            Expr::UnaryOp { op: UnaryOperator::Not, expr } => self.cond(expr, !negated)?,
            Expr::BinaryOp { left, op: op @ (BinaryOperator::And | BinaryOperator::Or), right } => {
                let and = (*op == BinaryOperator::And) != negated;
                let parts = vec![self.cond(left, negated)?, self.cond(right, negated)?];
                Cond::combine(and, parts)
            }
            Expr::BinaryOp { left, op, right } if comparison(op) => match (self.field(left)?, self.field(right)?) {
                (Some(_), Some(_)) => return Err(unsupported(format!("comparing two fields ('{}')", expr))),
                (Some(field), None) => {
                    let value = self.operand_value(right, expr)?;
                    field_compare(&field, op.clone(), value, negated)
                }
                (None, Some(field)) => {
                    let value = self.operand_value(left, expr)?;
                    field_compare(&field, flip(op), value, negated)
                }
                (None, None) => {
                    let (l, r) = (self.operand_value(left, expr)?, self.operand_value(right, expr)?);
                    Cond::constant(compare_values(&l, op, &r).map(|b| b != negated))
                }
            },
            Expr::IsNull(e) | Expr::IsNotNull(e) => {
                let field = self.require_field(e, expr)?;
                let is_null = matches!(expr, Expr::IsNull(_)) != negated;
                Cond::Filter(json!({ field: { (if is_null { "$eq" } else { "$ne" }): null } }))
            }
            Expr::IsTrue(e) | Expr::IsNotTrue(e) | Expr::IsFalse(e) | Expr::IsNotFalse(e) => {
                let field = self.require_field(e, expr)?;
                let target = matches!(expr, Expr::IsTrue(_) | Expr::IsNotTrue(_));
                let equal = matches!(expr, Expr::IsTrue(_) | Expr::IsFalse(_)) != negated;
                Cond::Filter(json!({ field: { (if equal { "$eq" } else { "$ne" }): target } }))
            }
            Expr::In { expr: e, target: InTarget::List(list), negated: not_in, .. } => {
                let field = self.require_field(e, expr)?;
                let values = list.iter().map(|v| self.value(v)).collect::<Result<Vec<_>>>()?;
                in_list(&field, values, *not_in != negated)
            }
            Expr::Between { expr: e, negated: not_between, low, high } => {
                let field = self.require_field(e, expr)?;
                let (low, high) = (self.value(low)?, self.value(high)?);
                if *not_between != negated {
                    Cond::combine(
                        false,
                        vec![field_compare(&field, BinaryOperator::Lt, low, false), field_compare(&field, BinaryOperator::Gt, high, false)],
                    )
                } else {
                    Cond::combine(
                        true,
                        vec![field_compare(&field, BinaryOperator::GtEq, low, false), field_compare(&field, BinaryOperator::LtEq, high, false)],
                    )
                }
            }
            Expr::Like { negated: not_like, any, expr: e, pattern, escape_char } => {
                if *any {
                    return Err(unsupported("LIKE ANY"));
                }
                let field = self.require_field(e, expr)?;
                let pattern = self.value(pattern)?;
                let escape = match escape_char {
                    None => None,
                    Some(c) => match self.value(c)? {
                        Value::String(s) if s.chars().count() == 1 => s.chars().next(),
                        _ => return Err(invalid("ESCAPE takes one character.")),
                    },
                };
                like(&field, &pattern, escape, *not_like != negated)?
            }
            Expr::ILike { .. } => return Err(unsupported("ILIKE (HexDB's string matching is case-sensitive; use LIKE)")),
            Expr::In { target: InTarget::Subquery(_), .. } | Expr::Exists { .. } | Expr::Subquery(_) => return Err(unsupported("subqueries")),
            Expr::Function(f) => return Err(unsupported(format!("the function {} in WHERE", f.name))),
            _ => {
                if let Some(field) = self.field(expr)? {
                    // A bare boolean field.
                    Cond::Filter(json!({ field: { "$eq": !negated } }))
                } else if let Some(value) = self.literal(expr)? {
                    Cond::constant(match value {
                        Value::Bool(b) => Some(b != negated),
                        Value::Null => None,
                        other => return Err(invalid(format!("WHERE {} isn't a condition.", other))),
                    })
                } else {
                    return Err(unsupported(format!("'{}' in WHERE", expr)));
                }
            }
        })
    }

    fn require_field(&mut self, expr: &Expr, context: &Expr) -> Result<String> {
        self.field(expr)?
            .ok_or_else(|| invalid(format!("'{}': the left side must be a field, not '{}'.", context, expr)))
    }

    fn operand_value(&mut self, expr: &Expr, context: &Expr) -> Result<Value> {
        self.literal(expr)?.ok_or_else(|| {
            invalid(format!("'{}': compare a field with a value; expressions like '{}' aren't supported.", context, expr))
        })
    }

    fn value(&mut self, expr: &Expr) -> Result<Value> {
        self.literal(expr)?.ok_or_else(|| invalid(format!("'{}' must be a value.", expr)))
    }

    // -- Names and values ----------------------------------------------------

    fn is_table(&self, name: &str) -> bool {
        self.alias.as_deref() == Some(name) || (self.alias.is_none() && self.table.as_deref() == Some(name))
    }

    /// A field reference as a dotted path, or `None` if `expr` isn't one.
    /// A leading table name or alias is dropped (`o.total` is `total`).
    fn field(&self, expr: &Expr) -> Result<Option<String>> {
        Ok(match expr {
            Expr::Nested(e) => self.field(e)?,
            Expr::Identifier(id) => Some(id.value.clone()),
            Expr::CompoundIdentifier(parts) => {
                let mut names: Vec<&str> = parts.iter().map(|p| p.value.as_str()).collect();
                if names.len() > 1 && self.is_table(names[0]) {
                    names.remove(0);
                }
                Some(names.join("."))
            }
            _ => None,
        })
    }

    /// A value: a literal, a parameter, or a negated number. `None` if `expr` isn't one.
    fn literal(&mut self, expr: &Expr) -> Result<Option<Value>> {
        Ok(match expr {
            Expr::Nested(e) => self.literal(e)?,
            Expr::Value(v) => Some(match &v.value {
                ast::Value::Number(text, _) => Value::Number(parse_number(text)?),
                ast::Value::SingleQuotedString(s)
                | ast::Value::EscapedStringLiteral(s)
                | ast::Value::NationalStringLiteral(s)
                | ast::Value::UnicodeStringLiteral(s)
                | ast::Value::TripleSingleQuotedString(s) => Value::String(s.clone()),
                ast::Value::Boolean(b) => Value::Bool(*b),
                ast::Value::Null => Value::Null,
                ast::Value::Placeholder(name) => self.params.get(name, (v.span.start.line, v.span.start.column))?,
                other => return Err(unsupported(format!("the value {}", other))),
            }),
            Expr::UnaryOp { op: op @ (UnaryOperator::Minus | UnaryOperator::Plus), expr: inner } => match self.literal(inner)? {
                Some(Value::Number(n)) if *op == UnaryOperator::Plus => Some(Value::Number(n)),
                Some(Value::Number(n)) => Some(Value::Number(negate(&n)?)),
                Some(other) => return Err(invalid(format!("can't negate {}.", other))),
                None => None,
            },
            // DATE '2026-01-01', TIMESTAMP '...': HexDB stores dates as strings.
            Expr::TypedString(typed) => match &typed.value.value {
                ast::Value::SingleQuotedString(s) => Some(Value::String(s.clone())),
                other => return Err(unsupported(format!("the value {}", other))),
            },
            _ => None,
        })
    }

    /// LIMIT / OFFSET / FETCH / TOP: a non-negative integer, or NULL (no limit).
    fn count(&mut self, expr: &Expr, clause: &str) -> Result<Option<usize>> {
        match self.value(expr)? {
            Value::Null => Ok(None),
            Value::Number(n) if n.as_u64().is_some() => Ok(Some(n.as_u64().unwrap_or(0) as usize)),
            other => Err(invalid(format!("{} must be a non-negative integer, not {}.", clause, other))),
        }
    }

    fn default_name(&self, expr: &Expr) -> String {
        match self.field(expr) {
            Ok(Some(path)) => path,
            _ => expr.to_string(),
        }
    }
}

fn check_wildcard(options: &ast::WildcardAdditionalOptions) -> Result<()> {
    if options.opt_ilike.is_some()
        || options.opt_exclude.is_some()
        || options.opt_except.is_some()
        || options.opt_replace.is_some()
        || options.opt_rename.is_some()
    {
        return Err(unsupported("options on *"));
    }
    Ok(())
}

fn single_name(name: &ObjectName) -> Result<String> {
    match name.0.as_slice() {
        [part] => part
            .as_ident()
            .map(|id| id.value.clone())
            .ok_or_else(|| invalid(format!("'{}' isn't a name.", name))),
        _ => Err(invalid(format!("'{}': name a tessellation directly, without a schema or database.", name))),
    }
}

fn min_option(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn split(path: &str) -> Vec<String> {
    path.split('.').map(String::from).collect()
}

fn select_error(expr: &Expr) -> anyhow::Error {
    invalid(format!(
        "'{}' isn't supported in SELECT: use fields, values and aggregates (COUNT, SUM, AVG, MIN, MAX).",
        expr
    ))
}

fn group_error(expr: &Expr) -> anyhow::Error {
    invalid(format!("GROUP BY '{}': group by fields.", expr))
}

/// `ORDER BY 2` / `GROUP BY 1`: a 0-based select item index.
fn position(expr: &Expr, items: usize) -> Result<Option<usize>> {
    let Expr::Value(v) = expr else { return Ok(None) };
    let ast::Value::Number(text, _) = &v.value else { return Ok(None) };
    match text.parse::<usize>() {
        Ok(n) if n >= 1 && n <= items => Ok(Some(n - 1)),
        _ => Err(invalid(format!("position {} is out of range: the SELECT list has {} items.", text, items))),
    }
}

/// The name an unqualified identifier gives, to match select aliases.
fn alias_of(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Identifier(id) => Some(id.value.as_str()),
        _ => None,
    }
}

fn find_item<'q>(items: &'q [Item], alias: &str) -> Option<&'q Expr> {
    items.iter().find_map(|i| match i {
        Item::Expr { expr, name } if name == alias => Some(*expr),
        _ => None,
    })
}

fn order_direction(order: &ast::OrderByExpr) -> Result<bool> {
    if order.options.nulls_first.is_some() || order.with_fill.is_some() {
        return Err(unsupported("NULLS FIRST / LAST and WITH FILL"));
    }
    match &order.options.sort {
        None | Some(OrderBySort::Asc) => Ok(false),
        Some(OrderBySort::Desc) => Ok(true),
        Some(other) => Err(unsupported(format!("ORDER BY ... {:?}", other))),
    }
}

fn is_similarity(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(f) if f.name.to_string().eq_ignore_ascii_case("similarity"))
}

fn has_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Function(f) => matches!(
            f.name.0.as_slice(),
            [part] if part.as_ident().is_some_and(|id| ["count", "sum", "avg", "min", "max"].contains(&id.value.to_ascii_lowercase().as_str()))
        ),
        Expr::Nested(e) | Expr::UnaryOp { expr: e, .. } | Expr::IsNull(e) | Expr::IsNotNull(e) => has_aggregate(e),
        Expr::BinaryOp { left, right, .. } => has_aggregate(left) || has_aggregate(right),
        _ => false,
    }
}

fn comparison(op: &BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Eq | BinaryOperator::NotEq | BinaryOperator::Lt | BinaryOperator::LtEq | BinaryOperator::Gt | BinaryOperator::GtEq
    )
}

/// `5 < x` is `x > 5`.
fn flip(op: &BinaryOperator) -> BinaryOperator {
    match op {
        BinaryOperator::Lt => BinaryOperator::Gt,
        BinaryOperator::LtEq => BinaryOperator::GtEq,
        BinaryOperator::Gt => BinaryOperator::Lt,
        BinaryOperator::GtEq => BinaryOperator::LtEq,
        other => other.clone(),
    }
}

/// `NOT (x < 5)` is `x >= 5` (both are false when x is null).
fn negate_op(op: &BinaryOperator) -> BinaryOperator {
    match op {
        BinaryOperator::Eq => BinaryOperator::NotEq,
        BinaryOperator::NotEq => BinaryOperator::Eq,
        BinaryOperator::Lt => BinaryOperator::GtEq,
        BinaryOperator::LtEq => BinaryOperator::Gt,
        BinaryOperator::Gt => BinaryOperator::LtEq,
        BinaryOperator::GtEq => BinaryOperator::Lt,
        other => other.clone(),
    }
}

/// `field op value` as a filter, with SQL's NULL rules.
fn field_compare(field: &str, op: BinaryOperator, value: Value, negated: bool) -> Cond {
    if value.is_null() {
        return Cond::Nothing; // a comparison with NULL is never true
    }
    let op = if negated { negate_op(&op) } else { op };
    Cond::Filter(match op {
        BinaryOperator::Eq => json!({ field: { "$eq": value } }),
        // Missing and null fields don't match `<>` in SQL.
        BinaryOperator::NotEq => json!({ field: { "$nin": [value, null] } }),
        BinaryOperator::Lt => json!({ field: { "$lt": value } }),
        BinaryOperator::LtEq => json!({ field: { "$lte": value } }),
        BinaryOperator::Gt => json!({ field: { "$gt": value } }),
        _ => json!({ field: { "$gte": value } }),
    })
}

fn in_list(field: &str, values: Vec<Value>, negated: bool) -> Cond {
    if negated {
        // `x NOT IN (1, NULL)` is never true.
        if values.iter().any(Value::is_null) {
            return Cond::Nothing;
        }
        let mut values = values;
        values.push(Value::Null);
        Cond::Filter(json!({ field: { "$nin": values } }))
    } else {
        let values: Vec<Value> = values.into_iter().filter(|v| !v.is_null()).collect();
        if values.is_empty() {
            return Cond::Nothing;
        }
        Cond::Filter(json!({ field: { "$in": values } }))
    }
}

/// LIKE with `%` at the start, the end, both, or neither; `_` isn't supported.
fn like(field: &str, pattern: &Value, escape: Option<char>, negated: bool) -> Result<Cond> {
    let pattern = match pattern {
        Value::Null => return Ok(Cond::Nothing),
        Value::String(s) => s,
        other => return Err(invalid(format!("LIKE needs a string pattern, not {}.", other))),
    };
    // Split into literal text and unescaped % positions.
    let mut text = String::new();
    let mut leading = false;
    let mut trailing = false;
    let mut chars = pattern.chars().peekable();
    let mut at_start = true;
    while let Some(c) = chars.next() {
        if Some(c) == escape {
            match chars.next() {
                Some(next) => text.push(next),
                None => return Err(invalid("LIKE pattern ends with the escape character.")),
            }
        } else if c == '%' {
            if at_start {
                leading = true;
            } else if chars.peek().is_none() || chars.clone().all(|c| c == '%') {
                trailing = true;
                break;
            } else {
                return Err(unsupported(format!(
                    "the LIKE pattern '{}': use % only at the start or end (prefix, suffix or substring matches)",
                    pattern
                )));
            }
            continue; // stays at_start for '%%'
        } else if c == '_' {
            return Err(unsupported(format!(
                "_ in the LIKE pattern '{}' (escape it to match a literal _: LIKE 'a\\_%' ESCAPE '\\')",
                pattern
            )));
        } else {
            text.push(c);
        }
        at_start = false;
    }
    let op = match (leading, trailing) {
        (false, false) => return Ok(field_compare(field, BinaryOperator::Eq, Value::String(text), negated)),
        _ if text.is_empty() => {
            // '%' matches any string.
            return Ok(if negated {
                Cond::Nothing
            } else {
                Cond::Filter(json!({ field: { "$ne": null } }))
            });
        }
        (false, true) => "$startsWith",
        (true, false) => "$endsWith",
        (true, true) => "$contains",
    };
    Ok(Cond::Filter(if negated {
        json!({ field: { "$not": { op: text }, "$ne": null } })
    } else {
        json!({ field: { op: text } })
    }))
}

fn parse_number(text: &str) -> Result<Number> {
    if let Ok(i) = text.parse::<i64>() {
        return Ok(Number::from(i));
    }
    if let Ok(u) = text.parse::<u64>() {
        return Ok(Number::from(u));
    }
    text.parse::<f64>()
        .ok()
        .and_then(Number::from_f64)
        .ok_or_else(|| invalid(format!("'{}' isn't a number HexDB can store.", text)))
}

fn negate(n: &Number) -> Result<Number> {
    if let Some(i) = n.as_i64() {
        if let Some(neg) = i.checked_neg() {
            return Ok(Number::from(neg));
        }
    }
    n.as_f64()
        .and_then(|f| Number::from_f64(-f))
        .ok_or_else(|| invalid(format!("can't negate {}.", n)))
}

/// SQL comparison of two values: `None` when either is null or they can't be compared.
fn compare_values(left: &Value, op: &BinaryOperator, right: &Value) -> Option<bool> {
    if left.is_null() || right.is_null() {
        return None;
    }
    let ord = compare(left, right).or_else(|| if left == right { Some(Ordering::Equal) } else { None });
    Some(match op {
        BinaryOperator::Eq => ord == Some(Ordering::Equal),
        BinaryOperator::NotEq => ord != Some(Ordering::Equal),
        BinaryOperator::Lt => ord? == Ordering::Less,
        BinaryOperator::LtEq => ord? != Ordering::Greater,
        BinaryOperator::Gt => ord? == Ordering::Greater,
        BinaryOperator::GtEq => ord? != Ordering::Less,
        _ => return None,
    })
}

impl Having {
    fn eval(&self, row: &Map<String, Value>) -> Option<bool> {
        let get = |o: &Operand| -> Value {
            match o {
                Operand::Key(k) => row.get(k).cloned().unwrap_or(Value::Null),
                Operand::Value(v) => v.clone(),
            }
        };
        match self {
            Having::Constant(v) => *v,
            Having::Not(inner) => inner.eval(row).map(|b| !b),
            Having::And(parts) => {
                let mut result = Some(true);
                for p in parts {
                    match p.eval(row) {
                        Some(false) => return Some(false),
                        None => result = None,
                        Some(true) => {}
                    }
                }
                result
            }
            Having::Or(parts) => {
                let mut result = Some(false);
                for p in parts {
                    match p.eval(row) {
                        Some(true) => return Some(true),
                        None => result = None,
                        Some(false) => {}
                    }
                }
                result
            }
            Having::Compare(l, op, r) => compare_values(&get(l), op, &get(r)),
            Having::IsNull(o) => Some(get(o).is_null()),
            Having::In(o, values) => {
                let v = get(o);
                if v.is_null() {
                    return None;
                }
                let mut result = Some(false);
                for candidate in values {
                    match compare_values(&v, &BinaryOperator::Eq, candidate) {
                        Some(true) => return Some(true),
                        None => result = None,
                        Some(false) => {}
                    }
                }
                result
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// Which page of a statement's rows to return.
#[derive(Debug, Clone, Default)]
pub struct SqlPage {
    /// Rows per page (`DEFAULT_SQL_PAGE_SIZE` if 0).
    pub size: usize,
    /// The `next` value from the previous page.
    pub cursor: Option<String>,
}

/// One result column. `type` is inferred from the page's values: boolean,
/// integer, number, string, json (objects, arrays or mixed types) or null.
#[derive(Debug, Clone, Serialize)]
pub struct SqlColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
}

/// A page of results.
#[derive(Debug, Clone, Serialize)]
pub struct SqlResult {
    pub columns: Vec<SqlColumn>,
    pub rows: Vec<Vec<Value>>,
    /// Pass back as `cursor` for the next page; `None` on the last page.
    pub next: Option<String>,
}

/// Where a page starts: rows already returned, and the document ID to continue after.
struct Cursor {
    returned: usize,
    after: Option<ulid::Ulid>,
}

impl Cursor {
    fn parse(text: Option<&str>) -> Result<Cursor> {
        let bad = || invalid("cursor isn't a value this endpoint returned as next.");
        let Some(text) = text else { return Ok(Cursor { returned: 0, after: None }) };
        if let Some(rest) = text.strip_prefix('o') {
            return Ok(Cursor { returned: rest.parse().map_err(|_| bad())?, after: None });
        }
        if let Some(rest) = text.strip_prefix('a') {
            let (n, id) = rest.split_once(':').ok_or_else(bad)?;
            return Ok(Cursor { returned: n.parse().map_err(|_| bad())?, after: Some(ulid::Ulid::from_string(id).map_err(|_| bad())?) });
        }
        Err(bad())
    }
}

impl HexDBEngine {
    /// Run a translated statement and return one page of rows. The caller's
    /// read permission on the tessellation must already have been checked.
    pub async fn sql(&self, query: &SqlQuery, page: &SqlPage) -> Result<SqlResult> {
        let size = match page.size {
            0 => DEFAULT_SQL_PAGE_SIZE,
            n => n.min(MAX_SQL_PAGE_SIZE),
        };
        let cursor = Cursor::parse(page.cursor.as_deref())?;
        // Rows still allowed by LIMIT, and how many this page may hold.
        let remaining = query.limit.map(|l| l.saturating_sub(cursor.returned));
        let want = remaining.map_or(size, |r| r.min(size));
        let start = query.offset.saturating_add(cursor.returned);
        let tess = query.tessellation.as_deref().unwrap_or_default();

        if let Body::General(general) = &query.body {
            // The whole result is computed, then paged by position.
            let out = self.run_general(general).await?;
            let columns = exec::output_columns(&out);
            let total = out.rows.len();
            let rows: Vec<Vec<Value>> = out.rows.into_iter().skip(cursor.returned).take(size).collect();
            let returned = cursor.returned + rows.len();
            let next = if returned < total { Some(format!("o{}", returned)) } else { None };
            return Ok(SqlResult { columns, rows, next });
        }

        let (names, rows, more, after): (Vec<String>, Vec<Vec<Value>>, bool, Option<ulid::Ulid>) = match &query.body {
            Body::General(_) => unreachable!("handled above"),
            Body::Constant(values) => {
                let names = values.iter().map(|(n, _)| n.clone()).collect();
                let row: Vec<Value> = values.iter().map(|(_, v)| v.clone()).collect();
                let rows = if start == 0 && want > 0 { vec![row] } else { Vec::new() };
                (names, rows, false, None)
            }
            Body::Similar { filter, field, by, columns } => {
                // The k nearest, computed once; OFFSET and paging cut from them.
                let k = query.limit.unwrap_or(0).saturating_add(query.offset);
                let request = crate::engine::SimilarQuery {
                    field: field.clone(),
                    vector: match by {
                        Nearness::Vector(v) => Some(v.clone()),
                        Nearness::Text(_) => None,
                    },
                    text: match by {
                        Nearness::Text(t) => Some(t.clone()),
                        Nearness::Vector(_) => None,
                    },
                    k,
                    min_score: None,
                    filter: Some(Filter::parse(filter)?),
                };
                let result = self.similar_documents(tess, &request).await?;
                let documents: Vec<Value> = result.documents.iter().skip(start).take(want).map(|d| d.to_api_json()).collect();
                let names = if documents.is_empty() { self.empty_doc_names(tess, columns).await? } else { doc_names(columns, &documents) };
                let rows = documents.iter().map(|d| doc_row(columns, &names, d)).collect::<Vec<_>>();
                let more = start + rows.len() < result.documents.len() && rows.len() == want;
                (names, rows, more, None)
            }
            Body::Documents { filter, sort, columns } => {
                if want == 0 {
                    (self.empty_doc_names(tess, columns).await?, Vec::new(), false, None)
                } else {
                    let request = DocumentQuery {
                        filter: Filter::parse(filter)?,
                        sort: sort.clone(),
                        offset: if cursor.after.is_some() { 0 } else { start },
                        limit: want,
                        after: cursor.after,
                        with_total: false,
                    };
                    let result = self.query_documents(tess, &request).await?;
                    let documents: Vec<Value> = result.documents.iter().map(|d| d.to_api_json()).collect();
                    // An empty page still describes `*` with the tessellation's columns,
                    // so clients see the same columns whether or not rows match.
                    let names = if documents.is_empty() { self.empty_doc_names(tess, columns).await? } else { doc_names(columns, &documents) };
                    let rows = documents.iter().map(|d| doc_row(columns, &names, d)).collect::<Vec<_>>();
                    let more = rows.len() == want && remaining != Some(want);
                    (names, rows, more, if sort.is_empty() { result.next } else { None })
                }
            }
            Body::Aggregate { filter, group_by, aggregates, sort, having, columns, count_only, sum_guards } => {
                let guard = |mut rows: Vec<Map<String, Value>>| {
                    for row in &mut rows {
                        for (sum, count) in sum_guards {
                            if row.get(count).and_then(Value::as_u64) == Some(0) {
                                row.insert(sum.clone(), Value::Null);
                            }
                        }
                    }
                    rows
                };
                let names: Vec<String> = columns.iter().map(|(n, _)| n.clone()).collect();
                let filter = Filter::parse(filter)?;
                let (groups, more): (Vec<Map<String, Value>>, bool) = if want == 0 {
                    (Vec::new(), false)
                } else if *count_only {
                    let count = self.count_matching(tess, &filter).await?;
                    let row: Map<String, Value> = aggregates.iter().map(|a| (a.name.clone(), json!(count))).collect();
                    (if start == 0 { vec![row] } else { Vec::new() }, false)
                } else if let Some(having) = having.as_deref().map(|(h, _)| h) {
                    let all = Aggregation::new(filter, group_by.clone(), aggregates.clone(), sort.clone(), 0, MAX_GROUPS)?;
                    let result = self.aggregate(tess, &all).await?;
                    let kept: Vec<_> = guard(result.rows).into_iter().filter(|row| having.eval(row) == Some(true)).collect();
                    let more = kept.len() > start.saturating_add(want);
                    (kept.into_iter().skip(start).take(want).collect(), more)
                } else {
                    let aggregation = Aggregation::new(filter, group_by.clone(), aggregates.clone(), sort.clone(), start, want)?;
                    let result = self.aggregate(tess, &aggregation).await?;
                    let more = result.total_groups > start.saturating_add(result.rows.len());
                    (guard(result.rows), more)
                };
                let rows = groups
                    .iter()
                    .map(|g| {
                        columns
                            .iter()
                            .map(|(_, source)| match source {
                                Source::Key(k) => g.get(k).cloned().unwrap_or(Value::Null),
                                Source::Constant(v) => v.clone(),
                            })
                            .collect()
                    })
                    .collect::<Vec<Vec<Value>>>();
                let more = more && rows.len() == want && remaining != Some(want);
                (names, rows, more, None)
            }
        };

        let returned = cursor.returned + rows.len();
        let next = match (more, after) {
            (false, _) => None,
            (true, Some(id)) => Some(format!("a{}:{}", returned, id)),
            (true, None) => Some(format!("o{}", returned)),
        };
        // A column that reads a field the schema types gets that type;
        // others are typed by this page's values.
        let fields = column_fields(&query.body, &names);
        let schema = self.schemas(tess).into_iter().max_by_key(|s| s.version);
        let columns = names
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                let declared = match fields[i].as_deref() {
                    Some("id") => Some("string"),
                    Some(f) => schema.as_ref().and_then(|s| s.fields.get(f)).and_then(|rule| scalar_kind(rule.kind)),
                    None => None,
                };
                SqlColumn { name, kind: declared.unwrap_or_else(|| column_type(rows.iter().map(|r| &r[i]))) }
            })
            .collect();
        Ok(SqlResult { columns, rows, next })
    }

    /// What a statement does: the reads (with the indexes they'd use and the rows those
    /// leave to read) and, with `analyze`, every operator's actual rows and time, from
    /// running it (the first page of a translated statement, all of a general one).
    pub async fn explain_sql(&self, query: &SqlQuery, analyze: bool) -> Result<crate::profile::Op> {
        use crate::profile::Op;
        let shown = |f: &Value| if f.is_null() || f.as_object().is_some_and(|m| m.is_empty()) { String::new() } else { format!(" where {}", f) };
        let tess = query.tessellation.as_deref().unwrap_or_default();
        let mut root = Op::new("Query", "");
        let page_size = query.limit.unwrap_or(DEFAULT_SQL_PAGE_SIZE).min(DEFAULT_SQL_PAGE_SIZE);
        match &query.body {
            Body::General(general) => {
                if analyze {
                    let started = std::time::Instant::now();
                    let (out, traced) = self.run_general_traced(general, true).await?;
                    root = traced.unwrap_or(root);
                    root.rows = Some(out.rows.len() as u64);
                    if general.tables().iter().all(|t| self.caller_sees_all(t)) {
                        root.millis = Some(started.elapsed().as_secs_f64() * 1000.0);
                    } else {
                        // Every step's time grows with rows a narrower role can't see.
                        strip_times(&mut root);
                    }
                } else {
                    for (table, filter) in general.scan_specs() {
                        let mut read = Op::new("Scan", format!("{}{}", table, shown(&filter)));
                        (read.estimated_rows, read.indexes) = self.read_estimate(&table, &filter).await?;
                        root.add_child(read);
                    }
                }
            }
            Body::Documents { filter, sort, .. } => {
                let detail = format!("{}{}{}", tess, shown(filter), if sort.is_empty() { String::new() } else { format!(" order by {}", sort.iter().map(|k| format!("{}{}", k.field, if k.descending { " desc" } else { "" })).collect::<Vec<_>>().join(", ")) });
                let mut read = Op::new("Read documents", detail);
                (read.estimated_rows, read.indexes) = self.read_estimate(tess, filter).await?;
                if analyze {
                    let request = DocumentQuery { filter: Filter::parse(filter)?, sort: sort.clone(), offset: query.offset, limit: page_size, after: None, with_total: false };
                    let page = self.query_documents(tess, &request).await?;
                    read.detail.push_str(&format!(" ({})", page.path));
                    read.rows = Some(page.documents.len() as u64);
                    read.documents_read = Some(page.scanned as u64);
                    read.millis = page.millis;
                    read.indexes = page.indexes;
                    root.rows = read.rows;
                    root.millis = read.millis;
                }
                root.add_child(read);
            }
            body => {
                let (op, filter) = match body {
                    Body::Aggregate { filter, group_by, aggregates, count_only, .. } => {
                        let what = if *count_only { "count".to_string() } else { format!("{} group key(s), {} aggregate(s)", group_by.len(), aggregates.len()) };
                        (Op::new("Aggregate", format!("{}{} ({})", tess, shown(filter), what)), Some(filter))
                    }
                    Body::Similar { filter, field, .. } => (Op::new("Vector search", format!("{} by {}{}", tess, field, shown(filter))), Some(filter)),
                    _ => (Op::new("Values", ""), None),
                };
                let mut op = op;
                if let Some(filter) = filter {
                    (op.estimated_rows, op.indexes) = self.read_estimate(tess, filter).await?;
                }
                if analyze {
                    let started = std::time::Instant::now();
                    let result = self.sql(query, &SqlPage { size: page_size, cursor: None }).await?;
                    op.rows = Some(result.rows.len() as u64);
                    op.millis = (tess.is_empty() || self.caller_sees_all(tess)).then(|| started.elapsed().as_secs_f64() * 1000.0);
                    root.rows = op.rows;
                    root.millis = op.millis;
                }
                root.add_child(op);
            }
        }
        Ok(root)
    }

    /// The rows a read would look at (what its indexes leave, or every document) and the
    /// indexes it would use, without reading a document.
    async fn read_estimate(&self, tess: &str, filter: &Value) -> Result<(Option<u64>, Vec<String>)> {
        let (_, plan) = self.prepare_filter(tess, &Filter::parse(filter)?);
        if !self.caller_sees_all(tess) {
            // Counts over every row would tell a narrower role about rows it can't see.
            return Ok((None, plan.map(|p| p.indexes).unwrap_or_default()));
        }
        Ok(match plan {
            Some(plan) => (Some(plan.candidates.len() as u64), plan.indexes),
            None => (Some(self.cached_count(tess).await as u64), Vec::new()),
        })
    }

    /// Column names when no document came back: `*` lists the tessellation's columns.
    async fn empty_doc_names(&self, tess: &str, columns: &[DocColumn]) -> Result<Vec<String>> {
        if !columns.iter().any(|c| matches!(c, DocColumn::All)) {
            return Ok(doc_names(columns, &[]));
        }
        let known: Map<String, Value> = self.sql_columns(tess).await?.into_iter().map(|c| (c.name, Value::Null)).collect();
        Ok(doc_names(columns, &[Value::Object(known)]))
    }
}

/// Drops every step's time from a plan.
fn strip_times(op: &mut crate::profile::Op) {
    op.millis = None;
    for child in &mut op.children {
        strip_times(child);
    }
}

/// The field each output column reads (`None` for values and aggregates).
fn column_fields(body: &Body, names: &[String]) -> Vec<Option<String>> {
    match body {
        Body::General(_) => vec![None; names.len()],
        Body::Constant(values) => vec![None; values.len()],
        Body::Aggregate { columns, .. } => columns
            .iter()
            .map(|(_, source)| match source {
                Source::Key(k) if !k.starts_with("$agg") => Some(k.clone()),
                _ => None,
            })
            .collect(),
        Body::Documents { columns, .. } | Body::Similar { columns, .. } => {
            let mut fields = Vec::with_capacity(names.len());
            let expanded = names.len() + 1 - columns.len();
            for column in columns {
                match column {
                    DocColumn::Field { path, .. } => fields.push(Some(path.join("."))),
                    DocColumn::Constant { .. } => fields.push(None),
                    DocColumn::All => {
                        let start = fields.len();
                        fields.extend(names[start..start + expanded].iter().map(|n| Some(n.clone())));
                    }
                }
            }
            fields
        }
    }
}

fn scalar_kind(kind: crate::schema::FieldType) -> Option<&'static str> {
    match kind {
        crate::schema::FieldType::String => Some("string"),
        crate::schema::FieldType::Number => Some("number"),
        crate::schema::FieldType::Integer => Some("integer"),
        crate::schema::FieldType::Boolean => Some("boolean"),
        _ => None,
    }
}

/// A column of a tessellation, for catalog queries (ODBC's SQLColumns).
#[derive(Debug, Clone, Serialize)]
pub struct SqlColumnInfo {
    pub name: String,
    /// boolean, integer, number, string or json (see `SqlColumn`).
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub nullable: bool,
    /// Where the column came from: `schema`, or `sample` (fields seen in documents).
    pub source: &'static str,
}

/// Documents read to find the fields of a tessellation without a schema.
pub const COLUMN_SAMPLE_SIZE: usize = 100;

impl HexDBEngine {
    /// The columns a SELECT * on `tess` returns, as the caller sees them: `id`,
    /// the current schema's fields, then (if the schema allows other fields,
    /// or there is none) the fields found in the first documents. Hidden
    /// fields of the caller's role are left out; masked ones read as strings.
    pub async fn sql_columns(&self, tess: &str) -> Result<Vec<SqlColumnInfo>> {
        let scope = self.caller_scope(tess, crate::auth::Action::Read);
        let visible = |name: &str| !scope.hidden.iter().any(|h| h == name || name.starts_with(&format!("{}.", h)));
        let mut columns = vec![SqlColumnInfo { name: "id".into(), kind: "string", nullable: false, source: "schema" }];
        let schema = self.schemas(tess).into_iter().max_by_key(|s| s.version);
        if let Some(schema) = &schema {
            for (name, rule) in &schema.fields {
                // A nested rule (`dims.width`) makes its top-level field a JSON column.
                if let Some((top, _)) = name.split_once('.') {
                    if visible(top) && !schema.fields.contains_key(top) && !columns.iter().any(|c| c.name == top) {
                        columns.push(SqlColumnInfo { name: top.to_string(), kind: "json", nullable: true, source: "schema" });
                    }
                    continue;
                }
                if !visible(name) {
                    continue;
                }
                let kind = match rule.kind {
                    crate::schema::FieldType::String => "string",
                    crate::schema::FieldType::Number => "number",
                    crate::schema::FieldType::Integer => "integer",
                    crate::schema::FieldType::Boolean => "boolean",
                    _ => "json",
                };
                columns.push(SqlColumnInfo { name: name.clone(), kind, nullable: !rule.required || rule.nullable, source: "schema" });
            }
        }
        if schema.as_ref().is_none_or(|s| s.additional_fields) {
            let query = DocumentQuery { limit: COLUMN_SAMPLE_SIZE, with_total: false, ..DocumentQuery::default() };
            let documents: Vec<Value> = self.query_documents(tess, &query).await?.documents.iter().map(|d| d.to_api_json()).collect();
            let names = doc_names(&[DocColumn::All], &documents);
            for name in names.into_iter().skip(1) {
                if columns.iter().any(|c| c.name == name) || !visible(&name) {
                    continue;
                }
                let kind = match column_type(documents.iter().map(|d| d.get(&name).unwrap_or(&Value::Null))) {
                    "null" => "string",
                    k => k,
                };
                columns.push(SqlColumnInfo { name, kind, nullable: true, source: "sample" });
            }
        }
        for column in columns.iter_mut() {
            if scope.mask_of(&column.name).is_some() {
                column.kind = "string";
            }
        }
        Ok(columns)
    }
}

/// Column names for a page of documents (`*` expands to the fields present).
fn doc_names(columns: &[DocColumn], documents: &[Value]) -> Vec<String> {
    let mut names = Vec::new();
    for column in columns {
        match column {
            DocColumn::Field { name, .. } | DocColumn::Constant { name, .. } => names.push(name.clone()),
            DocColumn::All => {
                let start = names.len();
                names.push("id".to_string());
                for doc in documents {
                    if let Value::Object(map) = doc {
                        for key in map.keys() {
                            if !key.starts_with('_') && !names[start..].contains(key) {
                                names.push(key.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    names
}

fn doc_row(columns: &[DocColumn], names: &[String], doc: &Value) -> Vec<Value> {
    let mut row = Vec::with_capacity(names.len());
    for column in columns {
        match column {
            DocColumn::Field { path, .. } => row.push(lookup(doc, path)),
            DocColumn::Constant { value, .. } => row.push(value.clone()),
            DocColumn::All => {
                // The names `*` expanded to follow this column's position.
                let start = row.len();
                let width = names.len() - columns.len() + 1;
                for name in &names[start..start + width] {
                    row.push(doc.get(name).cloned().unwrap_or(Value::Null));
                }
            }
        }
    }
    row
}

/// The value at a dotted path, or null.
fn lookup(doc: &Value, path: &[String]) -> Value {
    let mut current = doc;
    for part in path {
        match current.get(part) {
            Some(v) => current = v,
            None => return Value::Null,
        }
    }
    current.clone()
}

fn column_type<'v>(values: impl Iterator<Item = &'v Value>) -> &'static str {
    let mut kind = "null";
    for value in values {
        let this = match value {
            Value::Null => continue,
            Value::Bool(_) => "boolean",
            Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) | Value::Object(_) => "json",
        };
        kind = match (kind, this) {
            ("null", t) => t,
            (k, t) if k == t => k,
            ("integer", "number") | ("number", "integer") => "number",
            _ => "json",
        };
    }
    kind
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(sql: &str) -> Value {
        SqlQuery::parse(sql, &[]).unwrap_or_else(|e| panic!("{}: {:#}", sql, e)).describe()
    }

    fn filter(sql: &str) -> Value {
        translate(sql)["query"]["filter"].clone()
    }

    fn error(sql: &str) -> String {
        format!("{:#}", SqlQuery::parse(sql, &[]).expect_err(sql))
    }

    fn delete(sql: &str, params: &[Value]) -> Result<SqlDelete> {
        match SqlStatement::parse(sql, params)? {
            SqlStatement::Delete(d) => Ok(d),
            SqlStatement::Query(_) | SqlStatement::Explain { .. } => panic!("{} isn't a delete", sql),
        }
    }

    #[test]
    fn deletes_become_deletes_by_filter() {
        let d = delete("DELETE FROM orders WHERE status = 'void' AND total < ?", &[json!(5)]).unwrap();
        assert_eq!(d, SqlDelete { tessellation: "orders".into(), filter: json!({ "$and": [{ "status": { "$eq": "void" } }, { "total": { "$lt": 5 } }] }) });
        assert_eq!(delete("DELETE FROM orders o WHERE o.status IN ('a', 'b')", &[]).unwrap().filter, json!({ "status": { "$in": ["a", "b"] } }));
        assert_eq!(delete("DELETE FROM orders", &[]).unwrap().filter, json!({}), "no WHERE: everything (the request must say all)");
        assert_eq!(delete("DELETE FROM orders WHERE 1 = 1", &[]).unwrap().filter, json!({}));
        assert_eq!(delete("DELETE FROM orders WHERE 1 = 0", &[]).unwrap().filter, json!({ "$or": [] }));
        // SQL's NULL rules, as in a SELECT.
        assert_eq!(delete("DELETE FROM t WHERE a <> 'x'", &[]).unwrap().filter, json!({ "a": { "$nin": ["x", null] } }));
        assert_eq!(delete("DELETE FROM t WHERE a = $1", &[json!("k")]).unwrap().describe(), json!({ "delete": "t", "filter": { "a": { "$eq": "k" } } }));

        let refused = |sql: &str| format!("{:#}", delete(sql, &[]).expect_err(sql));
        assert!(refused("DELETE FROM t WHERE a IN (SELECT b FROM u)").contains("DELETE's WHERE"));
        assert!(refused("DELETE FROM t WHERE a * 2 > 3").contains("DELETE's WHERE"));
        assert!(refused("DELETE FROM t WHERE a = 1 RETURNING *").contains("RETURNING"));
        assert!(refused("DELETE FROM t USING u WHERE t.k = u.k").contains("USING"));
        assert!(refused("DELETE FROM t, u").contains("several tables"));
        assert!(format!("{:#}", delete("DELETE FROM t", &[json!(1)]).unwrap_err()).contains("isn't used"));
        // The read-only parse refuses it.
        assert!(error("DELETE FROM t WHERE a = 1").contains("only SELECT"));
        assert!(error("UPDATE t SET a = 1").contains("only SELECT"));
        assert!(matches!(SqlStatement::parse("SELECT * FROM t", &[]).unwrap(), SqlStatement::Query(_)));
        assert!(format!("{:#}", SqlStatement::parse("INSERT INTO t VALUES (1)", &[]).unwrap_err()).contains("SELECT and DELETE"));
    }

    #[test]
    fn where_clauses_become_filters() {
        assert_eq!(filter("SELECT * FROM t WHERE a = 1"), json!({ "a": { "$eq": 1 } }));
        assert_eq!(filter("SELECT * FROM t WHERE 5 < a"), json!({ "a": { "$gt": 5 } }));
        assert_eq!(filter("SELECT * FROM t WHERE a <> 'x'"), json!({ "a": { "$nin": ["x", null] } }));
        assert_eq!(
            filter("SELECT * FROM t WHERE a = 1 AND (b = 2 AND c >= -3.5)"),
            json!({ "$and": [{ "a": { "$eq": 1 } }, { "b": { "$eq": 2 } }, { "c": { "$gte": -3.5 } }] })
        );
        assert_eq!(
            filter("SELECT * FROM t WHERE NOT (a = 1 OR b < 2)"),
            json!({ "$and": [{ "a": { "$nin": [1, null] } }, { "b": { "$gte": 2 } }] })
        );
        assert_eq!(filter("SELECT * FROM t WHERE a IS NULL"), json!({ "a": { "$eq": null } }));
        assert_eq!(filter("SELECT * FROM t WHERE NOT a IS NULL"), json!({ "a": { "$ne": null } }));
        assert_eq!(filter("SELECT * FROM t WHERE a IN (1, 2, NULL)"), json!({ "a": { "$in": [1, 2] } }));
        assert_eq!(filter("SELECT * FROM t WHERE a NOT IN (1, 2)"), json!({ "a": { "$nin": [1, 2, null] } }));
        assert_eq!(filter("SELECT * FROM t WHERE a NOT IN (1, NULL)"), json!({ "$or": [] }));
        assert_eq!(filter("SELECT * FROM t WHERE a = NULL"), json!({ "$or": [] }));
        assert_eq!(
            filter("SELECT * FROM t WHERE a BETWEEN 1 AND 5"),
            json!({ "$and": [{ "a": { "$gte": 1 } }, { "a": { "$lte": 5 } }] })
        );
        assert_eq!(
            filter("SELECT * FROM t WHERE a NOT BETWEEN 1 AND 5"),
            json!({ "$or": [{ "a": { "$lt": 1 } }, { "a": { "$gt": 5 } }] })
        );
        assert_eq!(filter("SELECT * FROM t WHERE name LIKE 'Ad%'"), json!({ "name": { "$startsWith": "Ad" } }));
        assert_eq!(filter("SELECT * FROM t WHERE name LIKE '%a'"), json!({ "name": { "$endsWith": "a" } }));
        assert_eq!(filter("SELECT * FROM t WHERE name LIKE '%d%'"), json!({ "name": { "$contains": "d" } }));
        assert_eq!(filter("SELECT * FROM t WHERE name LIKE 'Ada'"), json!({ "name": { "$eq": "Ada" } }));
        assert_eq!(
            filter("SELECT * FROM t WHERE name NOT LIKE 'a!_%' ESCAPE '!'"),
            json!({ "name": { "$not": { "$startsWith": "a_" }, "$ne": null } })
        );
        assert_eq!(filter("SELECT * FROM t WHERE active"), json!({ "active": { "$eq": true } }));
        assert_eq!(filter("SELECT * FROM t WHERE NOT active"), json!({ "active": { "$eq": false } }));
        assert_eq!(filter("SELECT * FROM t WHERE active IS NOT TRUE"), json!({ "active": { "$ne": true } }));
        assert_eq!(filter("SELECT * FROM t WHERE 1 = 1 AND a = 2"), json!({ "a": { "$eq": 2 } }));
        assert_eq!(filter("SELECT * FROM t WHERE 1 = 0 OR a = 2"), json!({ "a": { "$eq": 2 } }));
        assert_eq!(filter("SELECT * FROM t WHERE 1 = 0"), json!({ "$or": [] }));
        assert_eq!(filter("SELECT * FROM t o WHERE o.author.name = 'Ada'"), json!({ "author.name": { "$eq": "Ada" } }));
        assert_eq!(filter("SELECT * FROM t WHERE placed >= DATE '2026-01-01'"), json!({ "placed": { "$gte": "2026-01-01" } }));
    }

    #[test]
    fn parameters_fill_in_order() {
        let params = [json!("ada"), json!(10), json!(3)];
        let q = SqlQuery::parse("SELECT * FROM t WHERE name = ? AND total > ? LIMIT ?", &params).unwrap();
        let d = q.describe();
        assert_eq!(d["query"]["filter"], json!({ "$and": [{ "name": { "$eq": "ada" } }, { "total": { "$gt": 10 } }] }));
        assert_eq!(d["limit"], json!(3));
        let q = SqlQuery::parse("SELECT * FROM t WHERE total > $2 AND name = $1", &[json!("x"), json!(1)]).unwrap();
        assert_eq!(q.describe()["query"]["filter"], json!({ "$and": [{ "total": { "$gt": 1 } }, { "name": { "$eq": "x" } }] }));
        assert!(format!("{:#}", SqlQuery::parse("SELECT * FROM t WHERE a = ?", &[]).unwrap_err()).contains("no value"));
        assert!(format!("{:#}", SqlQuery::parse("SELECT * FROM t", &[json!(1)]).unwrap_err()).contains("isn't used"));
    }

    #[test]
    fn aggregates_translate() {
        let d = translate(
            "SELECT customer, COUNT(*) AS n, SUM(total) FROM orders WHERE paid GROUP BY customer HAVING COUNT(*) > 2 ORDER BY 3 DESC LIMIT 5",
        );
        assert_eq!(d["aggregate"]["group_by"], json!(["customer"]));
        assert_eq!(d["aggregate"]["aggregates"], json!({ "$agg0": { "$count": "*" }, "$agg1": { "$sum": "total" }, "$agg2": { "$count": "total" } }));
        assert_eq!(d["aggregate"]["sort"], json!([{ "field": "$agg1", "descending": true }]));
        assert_eq!(d["having"], json!("COUNT(*) > 2"));
        assert_eq!(d["limit"], json!(5));
        assert_eq!(translate("SELECT COUNT(*) FROM t WHERE a = 1")["count"]["filter"], json!({ "a": { "$eq": 1 } }));
        assert_eq!(translate("SELECT DISTINCT status FROM t")["aggregate"]["group_by"], json!(["status"]));
        let d = translate("SELECT address.city AS city, COUNT(*) FROM t GROUP BY city ORDER BY city");
        assert_eq!(d["aggregate"]["group_by"], json!(["address.city"]));
        assert_eq!(d["aggregate"]["sort"], json!([{ "field": "address.city", "descending": false }]));
        assert_eq!(
            translate("SELECT COUNT(DISTINCT tag) FROM t")["aggregate"]["aggregates"],
            json!({ "$agg0": { "$countDistinct": "tag" } })
        );
        assert_eq!(translate("SELECT TOP 3 * FROM t")["limit"], json!(3));
        assert_eq!(translate("SELECT * FROM t FETCH FIRST 2 ROWS ONLY")["limit"], json!(2));
    }

    #[test]
    fn unsupported_sql_is_refused_with_a_reason() {
        assert!(error("DELETE FROM t").contains("only SELECT"));
        assert!(error("SELECT name, COUNT(*) FROM t").contains("GROUP BY"));
        assert!(error("SELECT 1; SELECT 2").contains("one statement"));
        assert!(error("WITH RECURSIVE r AS (SELECT 1) SELECT * FROM r").contains("WITH RECURSIVE"));
        assert!(error("SELECT a, ROW_NUMBER() OVER (ORDER BY a) FROM t").contains("window functions"));
        assert!(error("SELECT * FROM a NATURAL JOIN b").contains("NATURAL"));
        assert!(error("SELECT * FROM a JOIN b").contains("ON or USING"));
        assert!(error("SELECT * FROM (SELECT * FROM t)").contains("needs an alias"));
        let e = error("SELECT * FROM t WHERE SUM(a) > 1");
        assert!(e.contains("HAVING"), "{}", e);
        assert!(error("SELECT * FROM t, t").contains("appears twice"));
    }

    #[test]
    fn similarity_orders_a_limited_search() {
        let query = SqlQuery::parse("SELECT name, SIMILARITY(e, 'red apples') AS s FROM t WHERE n > 1 ORDER BY SIMILARITY(e, 'red apples') DESC LIMIT 5", &[]).unwrap();
        assert_eq!(query.describe()["similar"]["near"], json!({ "field": "e", "text": "red apples" }));
        let vector = SqlQuery::parse("SELECT * FROM t ORDER BY SIMILARITY(e, ?) DESC LIMIT 3", &[json!([0.5, 1])]).unwrap();
        assert_eq!(vector.describe()["similar"]["near"]["vector_dimensions"], 2);
        assert!(error("SELECT * FROM t ORDER BY SIMILARITY(e, 'x') DESC").contains("LIMIT"));
        assert!(error("SELECT * FROM t ORDER BY SIMILARITY(e, 'x') DESC LIMIT 101").contains("at most 100"));
        assert!(error("SELECT * FROM t ORDER BY SIMILARITY(e, 'x') LIMIT 3").contains("DESC"));
        assert!(error("SELECT * FROM t ORDER BY SIMILARITY(e, 'x') DESC, n LIMIT 3").contains("only sort key"));
        assert!(error("SELECT SIMILARITY(e, 'x') FROM t LIMIT 3").contains("ORDER BY"));
        assert!(error("SELECT SIMILARITY(e, 'y') FROM t ORDER BY SIMILARITY(e, 'x') DESC LIMIT 3").contains("must match"));
        assert!(error("SELECT COUNT(*) FROM t ORDER BY SIMILARITY(e, 'x') DESC LIMIT 3").contains("GROUP BY"));
    }

    #[test]
    fn richer_statements_use_the_general_executor() {
        for sql in [
            "SELECT * FROM a JOIN b ON a.x = b.x",
            "SELECT * FROM t WHERE a = b",
            "SELECT * FROM t WHERE UPPER(a) = 'X'",
            "SELECT * FROM t WHERE a LIKE 'a_b'",
            "SELECT total * 2 FROM t",
            "SELECT * FROM (SELECT * FROM t) x",
            "SELECT a FROM t UNION SELECT a FROM u",
            "WITH c AS (SELECT a FROM t) SELECT * FROM c",
            "SELECT a FROM t WHERE a IN (SELECT a FROM u)",
            "SELECT CASE WHEN a > 1 THEN 'big' ELSE 'small' END FROM t",
            "SELECT CURRENT_DATE, CURRENT_TIMESTAMP, NOW() FROM t",
            "SELECT * FROM (a JOIN b ON a.k = b.k) LEFT JOIN c ON c.k = a.k",
            "SELECT a FROM t WHERE a > ALL (SELECT a FROM u) OR a = ANY (SELECT b FROM u)",
            "SELECT YEAR(d), DAYOFWEEK(d), LOCATE('x', s), TRUNCATE(n, 1) FROM t",
        ] {
            assert_eq!(translate(sql)["executor"], "general", "{}", sql);
        }
        // Plain statements still become one query.
        assert!(translate("SELECT * FROM t WHERE a = 1").get("executor").is_none());
    }

    #[test]
    fn general_reads_get_pushed_filters() {
        let plan = translate("SELECT o.id, c.name FROM orders o JOIN customers c ON o.customer = c.id WHERE o.status = 'paid' AND c.country IN ('NL', 'BE')");
        assert_eq!(plan["reads"][0], json!({ "tessellation": "orders", "filter": { "status": { "$eq": "paid" } } }));
        assert_eq!(plan["reads"][1], json!({ "tessellation": "customers", "filter": { "country": { "$in": ["NL", "BE"] } } }));
        // Not into the null-filled side of an outer join.
        let plan = translate("SELECT * FROM a LEFT JOIN b ON a.k = b.k WHERE b.v = 1");
        assert_eq!(plan["reads"][1]["filter"], json!({}));
        // A LEFT join's ON narrows its right side's read.
        let plan = translate("SELECT * FROM a LEFT JOIN b ON a.k = b.k AND b.v = 1");
        assert_eq!(plan["reads"][1]["filter"], json!({ "v": { "$eq": 1 } }));
        // Parameters fill values anywhere.
        let q = SqlQuery::parse("SELECT a * ? FROM t WHERE b = ?", &[json!(2), json!("x")]).unwrap();
        assert_eq!(q.describe()["reads"][0]["filter"], json!({ "b": { "$eq": "x" } }));
        assert_eq!(q.tessellations(), vec!["t"]);
        let q = SqlQuery::parse("SELECT * FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k)", &[]).unwrap();
        assert_eq!(q.tessellations(), vec!["a", "b"]);
    }

    #[test]
    fn having_uses_three_valued_logic() {
        let row: Map<String, Value> = serde_json::from_value(json!({ "n": 3, "s": null })).unwrap();
        let gt = Having::Compare(Operand::Key("n".into()), BinaryOperator::Gt, Operand::Value(json!(2)));
        let null = Having::Compare(Operand::Key("s".into()), BinaryOperator::Gt, Operand::Value(json!(2)));
        assert_eq!(gt.eval(&row), Some(true));
        assert_eq!(null.eval(&row), None);
        assert_eq!(Having::Not(Box::new(null.clone())).eval(&row), None);
        assert_eq!(Having::Or(vec![null.clone(), gt.clone()]).eval(&row), Some(true));
        assert_eq!(Having::And(vec![null, gt]).eval(&row), None);
    }

    #[test]
    fn column_types_are_inferred() {
        assert_eq!(column_type([json!(1), json!(null), json!(2)].iter()), "integer");
        assert_eq!(column_type([json!(1), json!(2.5)].iter()), "number");
        assert_eq!(column_type([json!("a"), json!(1)].iter()), "json");
        assert_eq!(column_type([json!(null)].iter()), "null");
    }
}
