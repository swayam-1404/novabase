//! Deterministic `NovaQL` query planning and explain output.

#![forbid(unsafe_code)]

use std::fmt;
use std::ops::Bound::{self, Excluded, Included, Unbounded};

use nova_core::NovaId;
use nova_index::{IndexDefinition, IndexKey};
use nova_query::{BinaryOperator, Command, Expression, ExpressionKind, Literal, Query, Stage};

/// Physical access path selected for a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessPath {
    /// Command does not read a collection.
    Command,
    /// Deterministic full collection scan.
    CollectionScan {
        /// Scanned collection.
        collection: String,
    },
    /// Document ID lookup using the collection's primary key.
    PrimaryKey { collection: String, id: NovaId },
    /// Range access with a scan fallback for heterogeneous values.
    IndexRange {
        collection: String,
        index: String,
        key: IndexKey,
        direction: RangeDirection,
    },
    /// A range with both bounds available before execution.
    IndexInterval {
        collection: String,
        index: String,
        bounds: KeyRange,
    },
    /// Exact-key lookup through a persistent index.
    IndexScan {
        /// Indexed collection.
        collection: String,
        /// Selected index name.
        index: String,
        /// Exact lookup key.
        key: IndexKey,
    },
}

/// One bounded endpoint of a typed range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeDirection {
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

/// Index endpoints in the index's native comparison order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRange {
    pub lower: Bound<IndexKey>,
    pub upper: Bound<IndexKey>,
}

impl KeyRange {
    /// Converts a comparison to an index range.
    #[must_use]
    pub fn from_comparison(key: IndexKey, direction: RangeDirection) -> Self {
        let (lower, upper) = match direction {
            RangeDirection::Less => (Unbounded, Excluded(key)),
            RangeDirection::LessEqual => (Unbounded, Included(key)),
            RangeDirection::Greater => (Excluded(key), Unbounded),
            RangeDirection::GreaterEqual => (Included(key), Unbounded),
        };
        Self { lower, upper }
    }

    /// Returns true for contradictory bounds.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match (&self.lower, &self.upper) {
            (Included(lo), Included(hi)) => lo > hi,
            (Included(lo) | Excluded(lo), Included(hi) | Excluded(hi)) => lo >= hi,
            _ => false,
        }
    }

    fn intersect(&mut self, other: &Self) {
        if let Included(key) | Excluded(key) = &other.lower {
            let tighter = match &self.lower {
                Unbounded => true,
                Included(lo) => key > lo || (key == lo && matches!(other.lower, Excluded(_))),
                Excluded(lo) => key > lo,
            };
            if tighter {
                self.lower = other.lower.clone();
            }
        }
        if let Included(key) | Excluded(key) = &other.upper {
            let tighter = match &self.upper {
                Unbounded => true,
                Included(hi) => key < hi || (key == hi && matches!(other.upper, Excluded(_))),
                Excluded(hi) => key < hi,
            };
            if tighter {
                self.upper = other.upper.clone();
            }
        }
    }
}

/// Inspectable physical plan for one parsed query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPlan {
    /// Selected physical access path.
    pub access: AccessPath,
    /// Pipeline operator names in execution order.
    pub operators: Vec<&'static str>,
}

impl fmt::Display for QueryPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.access {
            AccessPath::Command => formatter.write_str("Command")?,
            AccessPath::CollectionScan { collection } => {
                write!(formatter, "CollectionScan({collection})")?;
            }
            AccessPath::PrimaryKey { collection, id } => {
                write!(formatter, "PrimaryKey({collection}, {id})")?;
            }
            AccessPath::IndexRange {
                collection,
                index,
                key,
                direction,
            } => write!(
                formatter,
                "IndexRange({collection}, {index}, {direction:?}, {key:?})"
            )?,
            AccessPath::IndexInterval {
                collection,
                index,
                bounds,
            } => write!(
                formatter,
                "IndexInterval({collection}, {index}, {:?} to {:?})",
                bounds.lower, bounds.upper
            )?,
            AccessPath::IndexScan {
                collection,
                index,
                key,
            } => write!(formatter, "IndexScan({collection}, {index}, {key:?})")?,
        }
        for operator in &self.operators {
            write!(formatter, " -> {operator}")?;
        }
        Ok(())
    }
}

/// Produces a deterministic plan from available definitions without statistics.
#[must_use]
pub fn plan(query: &Query, definitions: &[IndexDefinition]) -> QueryPlan {
    plan_with_costs(query, definitions, None, |_| None).0
}

/// Chooses a physical plan and reports whether its leading filter is total.
/// With no row count the planner uses index definitions only. A range estimate
/// must be absent unless every indexed row is comparable to its bound.
#[must_use]
pub fn plan_with_costs(
    query: &Query,
    definitions: &[IndexDefinition],
    rows: Option<usize>,
    estimate: impl Fn(&AccessPath) -> Option<usize>,
) -> (QueryPlan, bool) {
    let collection = match &query.command {
        Command::Get { collection }
        | Command::Update { collection }
        | Command::Delete { collection } => Some(collection),
        _ => None,
    };
    let (access, filter_is_total) = collection.map_or((AccessPath::Command, true), |collection| {
        let scan = AccessPath::CollectionScan {
            collection: collection.clone(),
        };
        let Some(Stage::Filter(filter)) = query.stages.first() else {
            return (scan, true);
        };
        let mut search = CandidateSearch {
            collection,
            definitions,
            estimate,
            static_plan: rows.is_none(),
            candidates: Vec::new(),
        };
        let total = search.collect(filter);
        let access = search.pick(rows).unwrap_or(scan);
        (access, total)
    });
    (
        QueryPlan {
            access,
            operators: query.stages.iter().map(stage_name).collect(),
        },
        filter_is_total,
    )
}

struct CandidateSearch<'a, F> {
    collection: &'a str,
    definitions: &'a [IndexDefinition],
    estimate: F,
    static_plan: bool,
    candidates: Vec<AccessPath>,
}

impl<F: Fn(&AccessPath) -> Option<usize>> CandidateSearch<'_, F> {
    fn collect(&mut self, predicate: &Expression) -> bool {
        let ExpressionKind::Binary {
            left,
            operator,
            right,
        } = &predicate.kind
        else {
            return matches!(predicate.kind, ExpressionKind::Literal(Literal::Boolean(_)));
        };
        if *operator == BinaryOperator::And {
            // A restriction to the right of a fallible term could hide errors.
            return self.collect(left) && self.collect(right);
        }
        if !simple(left) || !simple(right) {
            return false;
        }
        let equality = matches!(operator, BinaryOperator::Equal | BinaryOperator::NotEqual);
        let term = path_literal(left, right)
            .map(|(field, key)| (field, key, *operator))
            .or_else(|| {
                path_literal(right, left).map(|(field, key)| (field, key, flip(*operator)))
            });
        let Some((field, key, op)) = term else {
            return equality;
        };
        if op == BinaryOperator::Equal {
            self.add_equal(field, &key);
            return true;
        }
        if equality {
            return true;
        }
        if field == ["_id"] {
            return false;
        } // String equality coercion does not apply to ordering.
        let direction = match op {
            BinaryOperator::Less => RangeDirection::Less,
            BinaryOperator::LessEqual => RangeDirection::LessEqual,
            BinaryOperator::Greater => RangeDirection::Greater,
            BinaryOperator::GreaterEqual => RangeDirection::GreaterEqual,
            _ => return false,
        };
        self.add_range(field, &key, direction)
    }

    fn matching(&self, field: &[String]) -> Vec<String> {
        self.definitions
            .iter()
            .filter(|d| d.collection == self.collection && d.field == field)
            .map(|d| d.name.clone())
            .collect()
    }

    fn add_equal(&mut self, field: &[String], key: &IndexKey) {
        if field == ["_id"] {
            if let IndexKey::NovaId(id) = key {
                self.candidates.push(AccessPath::PrimaryKey {
                    collection: self.collection.into(),
                    id: *id,
                });
            }
            return;
        }
        for index in self.matching(field) {
            self.candidates.push(AccessPath::IndexScan {
                collection: self.collection.into(),
                index,
                key: key.clone(),
            });
        }
    }

    fn add_range(&mut self, field: &[String], key: &IndexKey, direction: RangeDirection) -> bool {
        let mut total = false;
        for index in self.matching(field) {
            let range = AccessPath::IndexRange {
                collection: self.collection.into(),
                index: index.clone(),
                key: key.clone(),
                direction,
            };
            if self.static_plan {
                self.candidates.push(range);
                continue;
            }
            if (self.estimate)(&range).is_none() {
                continue;
            }
            total = true;
            let bounds = KeyRange::from_comparison(key.clone(), direction);
            let prior = self.candidates.iter_mut().find(|p| matches!(p,
                AccessPath::IndexRange { index: old, .. } | AccessPath::IndexInterval { index: old, .. } if old == &index));
            match prior {
                Some(AccessPath::IndexInterval { bounds: old, .. }) => old.intersect(&bounds),
                Some(old @ AccessPath::IndexRange { .. }) => {
                    if let AccessPath::IndexRange { key, direction, .. } = old {
                        let mut joined = KeyRange::from_comparison(key.clone(), *direction);
                        joined.intersect(&bounds);
                        *old = AccessPath::IndexInterval {
                            collection: self.collection.into(),
                            index,
                            bounds: joined,
                        };
                    }
                }
                _ => self.candidates.push(range),
            }
        }
        total
    }

    fn pick(self, rows: Option<usize>) -> Option<AccessPath> {
        self.candidates
            .into_iter()
            .filter_map(|path| {
                let cost = match (rows, &path) {
                    (None, _) | (_, AccessPath::PrimaryKey { .. }) => 0,
                    (Some(rows), _) => {
                        // Four sequential rows approximate the cost of an indirect fetch.
                        let candidates = (self.estimate)(&path)?;
                        let cost = if candidates == 0 {
                            0
                        } else {
                            candidates.saturating_mul(4).saturating_add(8)
                        };
                        if cost >= rows {
                            return None;
                        }
                        cost
                    }
                };
                Some((cost, path))
            })
            .min_by(|(a, left), (b, right)| {
                a.cmp(b)
                    .then_with(|| preference(left).cmp(&preference(right)))
            })
            .map(|(_, path)| path)
    }
}

fn preference(path: &AccessPath) -> (u8, &str) {
    match path {
        AccessPath::PrimaryKey { .. } => (0, ""),
        AccessPath::IndexScan { index, .. } => (1, index),
        AccessPath::IndexRange { index, .. } | AccessPath::IndexInterval { index, .. } => {
            (2, index)
        }
        _ => (3, ""),
    }
}

fn simple(e: &Expression) -> bool {
    matches!(e.kind, ExpressionKind::Path(_) | ExpressionKind::Literal(_))
        || signed_key(e).is_some()
}

fn signed_key(e: &Expression) -> Option<IndexKey> {
    use nova_query::UnaryOperator::{Negate, Positive};
    let ExpressionKind::Unary { operator, operand } = &e.kind else {
        return None;
    };
    match (operator, &operand.kind) {
        (Negate, ExpressionKind::Literal(Literal::Integer(n))) => {
            n.checked_neg().map(IndexKey::Int64)
        }
        (Positive, ExpressionKind::Literal(Literal::Integer(n))) => Some(IndexKey::Int64(*n)),
        (Negate, ExpressionKind::Literal(Literal::Float(n))) => Some(IndexKey::float64(-n)),
        (Positive, ExpressionKind::Literal(Literal::Float(n))) => Some(IndexKey::float64(*n)),
        _ => None,
    }
}

fn path_literal<'a>(
    path: &'a Expression,
    literal: &Expression,
) -> Option<(&'a [String], IndexKey)> {
    let ExpressionKind::Path(path) = &path.kind else {
        return None;
    };
    let key = match &literal.kind {
        ExpressionKind::Literal(Literal::Integer(n)) => IndexKey::Int64(*n),
        ExpressionKind::Literal(Literal::Float(n)) => IndexKey::float64(*n),
        ExpressionKind::Literal(Literal::String(s)) if path.segments == ["_id"] => {
            IndexKey::NovaId(s.parse().ok()?)
        }
        ExpressionKind::Literal(Literal::String(s)) => IndexKey::String(s.clone()),
        _ => signed_key(literal)?,
    };
    Some((&path.segments, key))
}

fn flip(op: BinaryOperator) -> BinaryOperator {
    match op {
        BinaryOperator::Less => BinaryOperator::Greater,
        BinaryOperator::LessEqual => BinaryOperator::GreaterEqual,
        BinaryOperator::Greater => BinaryOperator::Less,
        BinaryOperator::GreaterEqual => BinaryOperator::LessEqual,
        _ => op,
    }
}

const fn stage_name(stage: &Stage) -> &'static str {
    match stage {
        Stage::Filter(_) => "Filter",
        Stage::Project(_) => "Project",
        Stage::Sort(_) => "Sort",
        Stage::Limit(_) => "Limit",
        Stage::Skip(_) => "Skip",
        Stage::Set(_) => "Set",
    }
}

#[cfg(test)]
mod tests {
    use nova_query::parse;

    use super::*;

    fn definition(name: &str, field: &[&str]) -> IndexDefinition {
        IndexDefinition {
            name: name.to_owned(),
            collection: "students".to_owned(),
            field: field.iter().map(|segment| (*segment).to_owned()).collect(),
        }
    }

    #[test]
    fn equality_and_conjunction_choose_deterministic_index() {
        let query =
            parse("students.get { active == true and profile.score == 90 } | sort name | limit 2")
                .unwrap();
        let result = plan(
            &query,
            &[
                definition("z_score", &["profile", "score"]),
                definition("a_score", &["profile", "score"]),
            ],
        );
        assert_eq!(
            result.access,
            AccessPath::IndexScan {
                collection: "students".to_owned(),
                index: "a_score".to_owned(),
                key: IndexKey::Int64(90),
            }
        );
        assert_eq!(result.operators, ["Filter", "Sort", "Limit"]);
    }

    #[test]
    fn unsupported_predicates_and_types_fall_back_to_scan() {
        for source in [
            "students.get { score > other }",
            "students.get { active == true }",
            "students.get { score == other }",
        ] {
            let query = parse(source).unwrap();
            assert!(matches!(
                plan(&query, &[definition("by_score", &["score"])]).access,
                AccessPath::CollectionScan { .. }
            ));
        }
    }

    #[test]
    fn explain_text_is_stable() {
        let query = parse("students.get { score == 90 }").unwrap();
        assert_eq!(
            plan(&query, &[definition("by_score", &["score"])]).to_string(),
            "IndexScan(students, by_score, Int64(90)) -> Filter"
        );
    }

    #[test]
    fn range_predicate_uses_index() {
        let query = parse("students.get { score >= 80 }").unwrap();
        let result = plan(&query, &[definition("by_score", &["score"])]);
        assert!(matches!(
            result.access,
            AccessPath::IndexRange {
                index,
                direction: RangeDirection::GreaterEqual,
                ..
            } if index == "by_score"
        ));
    }

    #[test]
    fn compound_range_predicates_use_index() {
        // age >= 30 and age <= 40 should use index on age
        let query = parse("students.get { age >= 30 and age <= 40 }").unwrap();
        let result = plan(&query, &[definition("by_age", &["age"])]);
        assert!(matches!(
            result.access,
            AccessPath::IndexRange { index, .. } if index == "by_age"
        ));
    }

    #[test]
    fn equality_on_integer_preferred_over_range() {
        // score == 90 and age >= 30: equality on score should win if indexed
        let query = parse("students.get { score == 90 and age >= 30 }").unwrap();
        let result = plan(
            &query,
            &[
                definition("by_score", &["score"]),
                definition("by_age", &["age"]),
            ],
        );
        // score == 90 is equality, so it should pick by_score (alphabetically first)
        assert!(matches!(
            result.access,
            AccessPath::IndexScan { index, .. } if index == "by_score"
        ));
    }

    #[test]
    fn range_with_different_field_falls_back() {
        let query = parse("students.get { age >= 30 }").unwrap();
        let result = plan(&query, &[definition("by_score", &["score"])]);
        assert!(matches!(result.access, AccessPath::CollectionScan { .. }));
    }

    #[test]
    fn primary_key_lookup() {
        // Use a valid NovaId format - 32 hex chars after nova_
        let query =
            parse("students.get { _id == \"nova_000001a2731e03ae5eb761fc9d8a4567\" }").unwrap();
        let result = plan(&query, &[definition("by_score", &["score"])]);
        assert!(matches!(
            result.access,
            AccessPath::PrimaryKey { id, .. } if id.to_string() == "nova_000001a2731e03ae5eb761fc9d8a4567"
        ));
    }
}
