//! Statements over the rows of one model: selects, counts and deletes. Their
//! conditions come from the same compiler as those of whole selections, so a
//! rule reaches the same rows whatever asks for them.

use std::sync::Arc;

use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use super::compile::{Compiler, json_array};
use super::level::order_by;
use super::{Layout, PlanError, Result, decode};
use crate::abilities::Mask;
use crate::filter;
use crate::heavy::Text;
use crate::loader::{ListArgs, Row};
use crate::meta::Meta;
use crate::session::Session;

/// The rows of one model to read.
#[derive(Default)]
pub(crate) struct Select {
    /// Their condition, order and page.
    pub args: ListArgs,

    /// Tells the columns each row hides.
    pub mask: Option<Arc<Mask>>,

    /// Locks the rows until the transaction ends. A row another transaction
    /// is changing is waited for, and checked again as it is then.
    pub lock: bool,

    /// Leaves out rows that go beyond this. Toasty can't, and reads them all.
    pub most_each: Option<MostEach>,
}

/// The first rows of each group with the same values in some fields.
pub(crate) struct MostEach {
    pub fields: Vec<usize>,
    pub most: usize,
}

/// The rows of a [`Select`].
pub(crate) struct Selected {
    pub rows: Vec<Row>,

    /// The columns whose type the statement can't read, by field index. They
    /// are null in the rows.
    pub missing: Vec<usize>,
}

impl Session {
    pub(super) fn compiler(&self) -> Compiler<'_> {
        Compiler::new(&self.shared)
    }

    /// Reads rows without their relations.
    pub(crate) async fn select_flat(&self, model: ModelId, select: &Select) -> Result<Selected> {
        let (statement, params, layout) = select_sql(self.compiler(), model, select)?;
        let texts = self.texts(&statement, params).await?;
        let rows = texts.iter().map(|text| decode::decode_row(self.meta(), &layout, text));

        let known = |index: &usize| layout.columns.contains(index);
        let missing = self.meta().model(model).columns.iter().map(|c| c.index).filter(|index| !known(index)).collect();
        Ok(Selected { rows: rows.collect::<Result<_>>()?, missing })
    }

    /// Counts the rows of `model` that match `filter`.
    pub(crate) async fn count_flat(&self, model: ModelId, filter: &Expr) -> Result<u64> {
        let mut c = self.compiler();
        let scope = c.scope(model);
        let from = c.from(&scope);
        let condition = c.filter(filter, &[scope])?;
        let sql = format!("SELECT count(*)::text FROM {from} WHERE {condition}");

        let (statement, params) = c.finish(sql)?;
        let count = self.one(statement, params).await?;
        count.parse().map_err(|_| PlanError::Failed(crate::Error::new(format!("unexpected count {count}"))))
    }

    /// Deletes the rows of `model` matching `filter`, and no others.
    pub(crate) fn delete_statement(&self, model: ModelId, filter: &Expr) -> Result<toasty::sql::Statement> {
        let mut c = self.compiler();
        let scope = c.scope(model);
        let from = c.from(&scope);
        let condition = c.filter(filter, &[scope])?;

        let statement = toasty::sql::statement(format!("DELETE FROM {from} WHERE {condition}"));
        Ok(c.params.into_iter().fold(statement, |s, p| s.bind_typed(p.value, p.ty)))
    }
}

/// The statement of `select`, one row of text for each row, and how to read it.
fn select_sql(mut c: Compiler<'_>, model: ModelId, select: &Select) -> Result<(Text, Vec<TypedValue>, Layout)> {
    let meta: &Meta = c.meta;
    let m = meta.model(model);
    let scopes = [c.scope(model)];
    let [scope] = &scopes;

    let mut columns = Vec::new();
    let mut items = Vec::new();
    for column in &m.columns {
        match c.output(scope, column) {
            Ok(item) => {
                columns.push(column.index);
                items.push(item);
            }
            // the others are read by the key
            Err(PlanError::Unsupported(_)) if !m.primary_key.contains(&column.index) => {}
            Err(e) => return Err(e),
        }
    }

    if let Some(mask) = &select.mask {
        items.extend(c.mask_items(mask, &scopes)?);
    }

    let ListArgs { filter, order, limit, offset } = &select.args;
    let condition = c.filter(filter.as_ref().unwrap_or(&filter::always()), &scopes)?;
    let from = c.from(scope);
    let row = json_array(&items);
    let order_by = match &order[..] {
        [] => String::new(),
        order => format!(" ORDER BY {}", order_by(&mut c, order, &scopes)?),
    };

    let mut sql = match &select.most_each {
        None => format!("SELECT {row}::text FROM {from} WHERE {condition}{order_by}"),
        Some(MostEach { fields, most }) => {
            let group = fields.iter().map(|field| c.col(scope, *field)).collect::<Result<Vec<_>>>()?.join(", ");
            format!(
                "SELECT t.r::text FROM (SELECT {row} AS r, row_number() OVER ({}) AS o, \
                 row_number() OVER (PARTITION BY {group}{order_by}) AS n \
                 FROM {from} WHERE {condition}) t WHERE t.n <= {most} ORDER BY t.o",
                order_by.trim_start()
            )
        }
    };

    sql.push_str(&super::level::page(*limit, *offset));

    if select.lock {
        sql.push_str(&format!(" FOR NO KEY UPDATE OF {}", scope.alias));
    }

    let (statement, params) = c.finish(sql)?;
    Ok((statement, params, Layout { model, columns, mask: select.mask.clone(), relations: vec![] }))
}
