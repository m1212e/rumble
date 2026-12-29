//! Where the paths in an expression lead, and what they read there.

use std::collections::{BTreeSet, HashSet};

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::visit::{self, Visit};
use toasty_core::stmt::{self, Expr, ExprReference, Query, Value};

use crate::meta::Meta;

/// A path to a field, `post.author.name`.
pub(crate) struct FieldPath {
    /// How many queries further out it starts.
    pub nesting: usize,

    /// The fields it leads through, here the index of `author` and that of
    /// `name`.
    pub steps: Vec<usize>,
}

impl FieldPath {
    pub fn of(e: &Expr) -> Option<Self> {
        match e {
            Expr::Reference(ExprReference::Field { nesting, index }) => {
                Some(Self { nesting: *nesting, steps: vec![*index] })
            }
            Expr::Project(p) => Self::projected(p),
            _ => None,
        }
    }

    /// A path that goes further than one field.
    pub fn projected(p: &stmt::ExprProject) -> Option<Self> {
        let Expr::Reference(ExprReference::Field { nesting, index }) = p.base.as_ref() else { return None };
        Some(Self { nesting: *nesting, steps: [&[*index], p.projection.as_slice()].concat() })
    }

    /// A path that may lead into the data of a variant: that is
    /// `[1 + variant, field]` of its enum.
    pub fn to_value(e: &Expr) -> Option<Self> {
        let Expr::Project(p) = e else { return Self::of(e) };
        let Expr::Variant(v) = p.base.as_ref() else { return Self::of(e) };
        let Self { nesting, steps } = Self::to_value(&v.base)?;
        Some(Self { nesting, steps: [&steps[..], &[1 + v.variant.index], p.projection.as_slice()].concat() })
    }
}

/// The models of the queries around an expression, innermost last.
pub(super) struct Queries(Vec<Option<ModelId>>);

impl Queries {
    /// Around a condition on rows of `model`.
    pub fn of(model: ModelId) -> Self {
        Self(vec![Some(model)])
    }

    pub fn outside() -> Self {
        Self(vec![])
    }

    pub fn enter(&mut self, model: Option<ModelId>) {
        self.0.push(model);
    }

    pub fn leave(&mut self) {
        self.0.pop();
    }

    /// The model of the query `nesting` levels further out.
    pub fn model(&self, nesting: usize) -> Option<ModelId> {
        self.0[self.0.len().checked_sub(nesting + 1)?]
    }
}

/// The model a query reads.
pub(super) fn model_of(query: &Query) -> Option<ModelId> {
    query.body.as_select().and_then(|select| select.source.model_id())
}

/// The type of an enum with data that a filter of `model` compares as a whole.
/// Toasty 0.12 gets that wrong: `contact != Contact::None` holds for every row.
pub(crate) fn whole_enum(meta: &Meta, model: ModelId, filter: &Expr) -> Option<String> {
    let mut search = WholeEnum { meta, queries: Queries::of(model), found: None };
    search.visit_expr(filter);
    search.found
}

struct WholeEnum<'a> {
    meta: &'a Meta,

    queries: Queries,

    /// The type of the first one found.
    found: Option<String>,
}

impl WholeEnum<'_> {
    fn check(&mut self, compared: &Expr) {
        self.found = self.found.take().or_else(|| self.enum_at(compared));
    }

    fn enum_at(&self, e: &Expr) -> Option<String> {
        let FieldPath { nesting, steps } = FieldPath::to_value(e)?;
        let model = self.queries.model(nesting)?;
        let (relations, column) = self.meta.split_path(model, &steps);
        let owner = relations.last().map_or(model, |r| r.target);
        let (index, inside) = column.split_first()?;
        let column = self.meta.model(owner).column_by_index(*index)?;
        self.meta.enum_with_data(column, inside).map(Into::into)
    }
}

impl Visit for WholeEnum<'_> {
    fn visit_stmt_query(&mut self, query: &Query) {
        self.queries.enter(model_of(query));
        visit::visit_stmt_query(self, query);
        self.queries.leave();
    }

    fn visit_expr_binary_op(&mut self, e: &stmt::ExprBinaryOp) {
        self.check(&e.lhs);
        self.check(&e.rhs);
        visit::visit_expr_binary_op(self, e);
    }

    fn visit_expr_in_list(&mut self, e: &stmt::ExprInList) {
        self.check(&e.expr);
        visit::visit_expr_in_list(self, e);
    }
}

/// Adds the models whose rows decide what `filter`, a condition on rows of
/// `model`, matches: those its paths lead through and its subqueries read.
pub(crate) fn models_read(meta: &Meta, model: ModelId, filter: &Expr, into: &mut HashSet<ModelId>) {
    ModelsRead { meta, queries: Queries::of(model), found: into, junction: false }.visit_expr(filter);
}

/// The fields of `model` that `filter`, a condition on its rows, is about.
pub(crate) fn fields_read(meta: &Meta, model: ModelId, filter: &Expr) -> BTreeSet<String> {
    let mut read = FieldsRead { depth: 0, found: BTreeSet::new() };
    read.visit_expr(filter);

    let m = meta.model(model);
    let column = |index| m.column_by_index(index).map(|c| &c.name);
    let name = |index| column(index).or_else(|| m.relation_by_index(index).map(|r| &r.name));
    read.found.into_iter().filter_map(name).cloned().collect()
}

struct FieldsRead {
    /// How many queries are around the current expression.
    depth: usize,

    found: BTreeSet<usize>,
}

impl Visit for FieldsRead {
    fn visit_stmt_query(&mut self, query: &Query) {
        self.depth += 1;
        visit::visit_stmt_query(self, query);
        self.depth -= 1;
    }

    fn visit_expr(&mut self, e: &Expr) {
        if let Some(FieldPath { nesting, steps }) = FieldPath::to_value(e)
            && nesting == self.depth
        {
            self.found.extend(steps.first());
        }

        visit::visit_expr(self, e);
    }
}

/// Whether `filter` follows a relation through a junction, which only the
/// planner can: to Toasty it is a plain relation, and other rows would match.
pub(crate) fn follows_junction(meta: &Meta, model: ModelId, filter: &Expr) -> bool {
    let mut read = ModelsRead { meta, queries: Queries::of(model), found: &mut HashSet::new(), junction: false };
    read.visit_expr(filter);
    read.junction
}

struct ModelsRead<'a> {
    meta: &'a Meta,

    queries: Queries,

    found: &'a mut HashSet<ModelId>,

    /// Whether a relation leads through a junction.
    junction: bool,
}

impl ModelsRead<'_> {
    fn follow(&mut self, e: &Expr) -> Option<()> {
        let FieldPath { nesting, steps } = FieldPath::to_value(e)?;
        let model = self.queries.model(nesting)?;
        let (relations, _) = self.meta.split_path(model, &steps);
        self.found.extend(relations.iter().map(|r| r.target));
        for junction in relations.iter().filter_map(|r| r.junction.as_ref()) {
            self.found.insert(junction.model);
            self.junction = true;
        }

        Some(())
    }
}

impl Visit for ModelsRead<'_> {
    fn visit_stmt_query(&mut self, query: &Query) {
        let model = model_of(query);
        self.found.extend(model);
        self.queries.enter(model);
        visit::visit_stmt_query(self, query);
        self.queries.leave();
    }

    fn visit_expr(&mut self, e: &Expr) {
        self.follow(e);
        visit::visit_expr(self, e);
    }
}

/// The value of an expression without columns. Embedded values come as
/// records of expressions: `Email("a@b.c")` is `["a@b.c"]`.
pub(crate) fn constant(e: &Expr) -> Option<Value> {
    let values = |items: &[Expr]| items.iter().map(constant).collect::<Option<Vec<_>>>();
    match e {
        Expr::Value(value) => Some(value.clone()),
        Expr::Record(record) => values(&record.fields).map(|v| Value::Record(stmt::ValueRecord::from_vec(v))),
        Expr::List(list) => values(&list.items).map(Value::List),
        _ => None,
    }
}
