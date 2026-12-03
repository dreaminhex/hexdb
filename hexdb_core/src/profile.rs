//! Execution diagnostics: what a query did, operator by operator.
//!
//! A `Profiler` is handed to the SQL executor only for `EXPLAIN ANALYZE`; without one,
//! tracing costs a branch. Operators that run more than once under the same parent (a
//! correlated subquery, a join's inner side) are merged into one node with `loops`.

use serde::Serialize;
use std::cell::RefCell;
use std::time::Instant;

/// One operator of a plan, with what it did.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Op {
    /// "Scan", "Hash join", "Filter", "Aggregate", "Sort"...
    pub op: String,
    /// What it works on: a table and its pushed-down filter, join keys, sort keys...
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// Rows the planner expected (from the indexes, or the shape's history), if it knew.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_rows: Option<u64>,
    /// Rows it produced (summed over loops); None when the statement didn't run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    /// Time spent in it and below it, in milliseconds (summed over loops).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub millis: Option<f64>,
    /// Times it ran (1 unless under a correlated subquery or the like).
    #[serde(skip_serializing_if = "is_one")]
    pub loops: u64,
    /// Indexes a read used.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<String>,
    /// Documents a read looked at (more than `rows` when a filter is checked after reading).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documents_read: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Op>,
}

fn is_one(n: &u64) -> bool {
    *n == 1
}

impl Op {
    pub fn new(op: impl Into<String>, detail: impl Into<String>) -> Op {
        Op { op: op.into(), detail: detail.into(), loops: 1, ..Default::default() }
    }

    /// Adds `child`, merged into an earlier child for the same operator and detail.
    pub fn add_child(&mut self, child: Op) {
        match self.children.iter_mut().find(|c| c.op == child.op && c.detail == child.detail) {
            Some(same) => same.absorb(child),
            None => self.children.push(child),
        }
    }

    fn absorb(&mut self, other: Op) {
        self.loops += other.loops;
        self.rows = add(self.rows, other.rows);
        self.millis = match (self.millis, other.millis) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
        };
        self.documents_read = add(self.documents_read, other.documents_read);
        self.estimated_rows = self.estimated_rows.or(other.estimated_rows);
        for i in other.indexes {
            if !self.indexes.contains(&i) {
                self.indexes.push(i);
            }
        }
        for child in other.children {
            self.add_child(child);
        }
    }

    /// The plan as indented lines, as `EXPLAIN` shows it in SQL clients.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.write_lines(0, &mut out);
        out
    }

    fn write_lines(&self, depth: usize, out: &mut Vec<String>) {
        let mut line = format!("{}{}", "  ".repeat(depth), if depth > 0 { "-> " } else { "" });
        line.push_str(&self.op);
        if !self.detail.is_empty() {
            line.push_str(&format!(" {}", self.detail));
        }
        let mut facts = Vec::new();
        if let Some(e) = self.estimated_rows {
            facts.push(format!("estimated rows={}", e));
        }
        if let Some(r) = self.rows {
            facts.push(format!("rows={}", r));
        }
        if let Some(m) = self.millis {
            facts.push(format!("time={:.3} ms", m));
        }
        if self.loops != 1 {
            facts.push(format!("loops={}", self.loops));
        }
        if let Some(d) = self.documents_read {
            facts.push(format!("documents read={}", d));
        }
        if !self.indexes.is_empty() {
            facts.push(format!("indexes={}", self.indexes.join(",")));
        }
        if !facts.is_empty() {
            line.push_str(&format!("  ({})", facts.join(", ")));
        }
        out.push(line);
        for child in &self.children {
            child.write_lines(depth + 1, out);
        }
    }
}

fn add(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    }
}

/// Builds an operator tree as the executor runs: each traced call is a node under the
/// call that encloses it.
pub struct Profiler {
    stack: RefCell<Vec<Op>>,
}

impl Profiler {
    pub fn new(root: Op) -> Profiler {
        Profiler { stack: RefCell::new(vec![root]) }
    }

    /// Runs `f` as the operator `op`, recording its rows and time.
    pub fn trace<T, E>(&self, op: &str, detail: String, rows: impl Fn(&T) -> usize, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        self.stack.borrow_mut().push(Op::new(op, detail));
        let started = Instant::now();
        let result = f();
        let mut node = self.stack.borrow_mut().pop().expect("a traced operator is on the stack");
        node.millis = Some(started.elapsed().as_secs_f64() * 1000.0);
        if let Ok(value) = &result {
            node.rows = Some(rows(value) as u64);
        }
        self.attach(node);
        result
    }

    /// Sets the detail of the operator running now (decided once it runs, like a join's method).
    pub fn detail(&self, detail: String) {
        if let Some(current) = self.stack.borrow_mut().last_mut() {
            current.detail = detail;
        }
    }

    /// Adds a finished node (a read measured elsewhere) under the current operator.
    pub fn attach(&self, node: Op) {
        if let Some(parent) = self.stack.borrow_mut().last_mut() {
            parent.add_child(node);
        }
    }

    /// The root, with everything traced under it.
    pub fn finish(self) -> Op {
        let mut stack = self.stack.into_inner();
        let mut root = stack.remove(0);
        for left in stack {
            root.add_child(left);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nests_and_merges_repeated_operators() {
        let p = Profiler::new(Op::new("Query", ""));
        let out: Result<Vec<u8>, ()> = p.trace("Hash join", "a.id = b.a".into(), Vec::len, || {
            for _ in 0..3 {
                let _: Result<Vec<u8>, ()> = p.trace("Subquery", "#1".into(), Vec::len, || Ok(vec![1, 2]));
            }
            Ok(vec![1, 2, 3, 4])
        });
        assert_eq!(out.unwrap().len(), 4);
        let root = p.finish();
        let join = &root.children[0];
        assert_eq!((join.op.as_str(), join.rows), ("Hash join", Some(4)));
        assert_eq!(join.children.len(), 1, "three runs of one subquery are one node");
        assert_eq!((join.children[0].loops, join.children[0].rows), (3, Some(6)));
        let lines = root.lines();
        assert!(lines[1].starts_with("  -> Hash join a.id = b.a  (rows=4"), "{:?}", lines);
        assert!(lines[2].contains("loops=3"), "{:?}", lines);
    }

    #[test]
    fn a_failed_operator_has_no_rows() {
        let p = Profiler::new(Op::new("Query", ""));
        let failed: Result<Vec<u8>, &str> = p.trace("Sort", String::new(), Vec::len, || Err("over budget"));
        assert!(failed.is_err());
        let root = p.finish();
        assert_eq!(root.children[0].rows, None);
        assert!(root.children[0].millis.is_some());
    }
}
