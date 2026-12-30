//! Paths to fields by name, which filters are built on.
//!
//! The untyped twin of `Model::fields()`: what Rust writes as
//! `Post::fields().author().name()` is `["author", "name"]` here.

use rumble::engine::meta::Meta;
use rumble::engine::{Error, filter};
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Path, Type};

/// The end of a path: the model it lands on and, for a column, its type.
#[derive(Debug, Clone)]
pub struct Target {
    pub model: ModelId,
    pub column: Option<Type>,

    /// The path ends on a has-many relation.
    pub many: bool,

    /// The path's last field, seen from the model that has it.
    pub leaf: Path,

    /// The relations the path leads through.
    hops: Vec<Hop>,
}

/// A step over a relation, and which rows count as related.
#[derive(Debug, Clone)]
struct Hop {
    path: Path,
    target: ModelId,
    rows: Expr,
}

impl Target {
    /// Whether a relation on the way has a filter of its own.
    pub fn filtered(&self) -> bool {
        self.hops.iter().any(|h| h.rows != filter::always())
    }

    /// A related row at the end of the path matches `matching`, which reads
    /// that row's model (for a column: the model that has it).
    pub fn reaches(&self, matching: Expr) -> Expr {
        self.hops.iter().rev().fold(matching, |inner, hop| {
            filter::any(hop.path.clone(), hop.target, filter::and(vec![hop.rows.clone(), inner]))
        })
    }

    /// The column is not null; false where no related row is found. Toasty
    /// folds null checks over a relation's path to a constant, so this asks
    /// for the row.
    pub fn is_not_null(&self) -> Expr {
        self.reaches(if self.column.is_some() { filter::is_not_null(self.leaf.clone()) } else { filter::always() })
    }
}

/// Resolves `["author", "name"]` on `post` to a Toasty path.
pub fn resolve(meta: &Meta, model: ModelId, segments: &[&str]) -> Result<(Path, Target), Error> {
    let mut out: Option<Path> = None;
    let mut target = Target { model, column: None, many: false, leaf: Path::model(model), hops: vec![] };
    for (i, segment) in segments.iter().enumerate() {
        let m = meta.model(target.model);
        let step = if let Some(c) = m.column(segment) {
            if i + 1 != segments.len() {
                return Err(Error::new(format!("`{segment}` on `{}` is a column, it has no fields", m.name)));
            }

            target.column = Some(c.ty.clone());
            c.path(target.model)
        } else if let Some(r) = m.relation(segment) {
            let step = Path::field(target.model, r.index);
            target.many = r.many;
            target.model = r.target;
            target.hops.push(Hop { path: step.clone(), target: r.target, rows: r.rows() });
            step
        } else {
            return Err(Error::new(format!("unknown field `{segment}` on `{}`", m.name)));
        };

        match &mut out {
            None => out = Some(step.clone()),
            Some(p) => p.chain(&step),
        }

        target.leaf = step;
    }

    let path = out.ok_or_else(|| Error::new("empty path"))?;
    Ok((path, target))
}
