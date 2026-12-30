//! Conditions on related rows that one subquery can answer.

use toasty_core::stmt::{Expr, ExprInSubquery, ExprSet};

use crate::engine::filter;

/// The operands of an `OR`, with those that ask for a row of the same relation
/// in one: "a post matches A, or a post matches B" is "a post matches A or B".
/// Postgres then goes through the posts once. `None` when no two of them do.
pub(super) fn merged(operands: &[Expr]) -> Option<Vec<Expr>> {
    let mut all = Vec::new();
    alternatives(operands, &mut all);

    let mut branches: Vec<Branch<'_>> = Vec::new();
    for operand in &all {
        let related = related(operand);
        let same = related.and_then(|(relation, _)| branches.iter_mut().find(|b| b.asks_for(relation)));
        match (same, related) {
            (Some(branch), Some((_, filter))) => branch.filters.push(filter),
            (_, related) => branches.push(Branch { operand, filters: related.into_iter().map(|(_, f)| f).collect() }),
        }
    }

    (branches.len() < all.len()).then(|| branches.into_iter().map(Branch::into_expr).collect())
}

/// What is left of an `OR`: an operand, and with a relation the filters of all
/// that ask for its rows.
struct Branch<'e> {
    operand: &'e Expr,
    filters: Vec<&'e Expr>,
}

impl Branch<'_> {
    fn asks_for(&self, relation: &Expr) -> bool {
        related(self.operand).is_some_and(|(own, _)| own == relation)
    }

    fn into_expr(self) -> Expr {
        let mut merged = self.operand.clone();
        if self.filters.len() > 1
            && let Expr::InSubquery(subquery) = &mut merged
            && let ExprSet::Select(select) = &mut subquery.query.body
        {
            select.filter.expr = Some(any_of(&self.filters));
        }

        merged
    }
}

/// The operands of an `OR` and of those directly in it.
fn alternatives<'e>(operands: &'e [Expr], into: &mut Vec<&'e Expr>) {
    for operand in operands {
        match operand {
            Expr::Or(or) => alternatives(&or.operands, into),
            operand => into.push(operand),
        }
    }
}

/// The relation and the filter of a condition that is met by one related row
/// that matches.
fn related(e: &Expr) -> Option<(&Expr, &Expr)> {
    let Expr::InSubquery(ExprInSubquery { expr, query, negated: false, .. }) = e else { return None };
    let ExprSet::Select(select) = &query.body else { return None };
    let filter = select.filter.expr.as_ref()?;
    let is_plain = query.limit.is_none() && query.order_by.is_none() && select.returning.is_model();
    is_plain.then_some((expr, filter))
}

/// `filters` joined with `OR`. What all of them ask for (the caller's rights to
/// the related rows, mostly) is asked once, outside of the `OR`, where Postgres
/// can join.
fn any_of(filters: &[&Expr]) -> Expr {
    let (first, others) = filters.split_first().expect("at least two filters");
    let others: Vec<_> = others.iter().map(|f| conditions(f)).collect();
    let in_all: Vec<&Expr> =
        conditions(first).into_iter().filter(|c| others.iter().all(|other| other.contains(c))).collect();

    let rest = filters.iter().map(|f| {
        let own = conditions(f).into_iter().filter(|c| !in_all.contains(c));
        filter::and(own.cloned().collect())
    });

    let rest = filter::or(rest.collect());
    filter::and(in_all.into_iter().cloned().chain([rest]).collect())
}

/// The operands of an `AND` and of those directly in it.
fn conditions(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::And(and) => and.operands.iter().flat_map(conditions).collect(),
        e => vec![e],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A condition of its own for each number.
    fn condition(n: i64) -> Expr {
        Expr::is_null(Expr::from(n))
    }

    #[test]
    fn what_all_filters_ask_for_is_asked_once() {
        let [a, b, right] = [1, 2, 3].map(condition);
        let one = filter::and(vec![a.clone(), right.clone()]);
        let other = filter::and(vec![b.clone(), right.clone()]);
        let either = filter::or(vec![a, b]);
        assert_eq!(any_of(&[&one, &other]), filter::and(vec![right, either]));
    }

    #[test]
    fn a_filter_that_covers_the_others_is_enough() {
        let [a, right] = [1, 2].map(condition);
        let narrower = filter::and(vec![a, right.clone()]);
        assert_eq!(any_of(&[&right, &narrower]), right);
    }

    #[test]
    fn conditions_on_the_row_itself_stay() {
        assert!(merged(&[condition(1), condition(2)]).is_none());
    }
}
