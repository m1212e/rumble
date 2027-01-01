//! What a rule for tables made at runtime is asked, and how it makes its
//! answer: names and values, as there is no Rust type.

use std::sync::Arc;

use toasty_core::schema::app::ModelId;
use toasty_core::stmt::Expr;

use crate::api::{Error, Grant, Json};
use crate::engine::filter;
use crate::engine::graphql::camel_case;
use crate::engine::meta::{ColumnMeta, Meta};
use crate::engine::where_input::column_filter;

/// A caller wants to do something with a table.
#[derive(Clone)]
pub struct Access {
    table: Arc<str>,
    action: &'static str,
    is_ai: bool,
    model: ModelId,

    /// The columns; `None` when it is only asked whether there is any grant.
    meta: Option<Arc<Meta>>,
}

impl Access {
    pub(super) fn new(table: &str, model: ModelId, action: &'static str, meta: Arc<Meta>) -> Self {
        Self { table: table.into(), action, is_ai: false, model, meta: Some(meta) }
    }

    /// Asks whether someone may read a table at all, before its columns are read.
    pub(super) fn listed(table: &str, is_ai: bool) -> Self {
        Self { table: table.into(), action: "read", is_ai, model: ModelId(0), meta: None }
    }

    pub(super) fn with_ai(self, is_ai: bool) -> Self {
        Self { is_ai, ..self }
    }

    /// The table, as Postgres calls it.
    pub fn table(&self) -> &str {
        &self.table
    }

    /// `read`, `create`, `update` or `delete`.
    pub fn action(&self) -> &str {
        self.action
    }

    /// An AI agent is calling.
    pub fn is_ai(&self) -> bool {
        self.is_ai
    }

    /// Every row and column.
    pub fn all(&self) -> Grant {
        Grant::all()
    }

    /// The rows that match `conditions`, in the form clients filter with:
    /// `{"department": {"eq": "sales"}, "OR": [..]}`. One that says nothing is
    /// an error, as it may have been meant to.
    pub fn rows(&self, conditions: &Json) -> Result<Grant, Error> {
        let Some(meta) = &self.meta else { return Ok(Grant::all()) };
        let nothing = || Error::new(format!("a rule of \"{}\" has an empty condition", self.table));
        Ok(Grant::filter(self.conditions(meta, conditions)?.ok_or_else(nothing)?))
    }

    /// `grant` with these columns only, by their name in the database or in the
    /// API.
    pub fn columns<S: AsRef<str>>(&self, grant: Grant, columns: impl IntoIterator<Item = S>) -> Result<Grant, Error> {
        let Some(meta) = &self.meta else { return Ok(grant) };
        let names = columns.into_iter().map(|name| Ok(self.column(meta, name.as_ref())?.name.clone()));
        Ok(Grant { columns: Some(names.collect::<Result<_, Error>>()?), ..grant })
    }

    fn column<'m>(&self, meta: &'m Meta, name: &str) -> Result<&'m ColumnMeta, Error> {
        let model = meta.model(self.model);
        let unknown = || Error::new(format!("a rule of \"{}\" names the unknown column \"{name}\"", self.table));
        model.column(name).or_else(|| model.column(&camel_case(name))).ok_or_else(unknown)
    }

    fn conditions(&self, meta: &Meta, conditions: &Json) -> Result<Option<Expr>, Error> {
        let Json::Object(fields) = conditions else {
            return Err(Error::new(format!("a rule of \"{}\" has no conditions but {conditions}", self.table)));
        };

        let mut all = Vec::new();
        for (name, value) in fields {
            let condition = match name.as_str() {
                "AND" => self.each(meta, value)?.map(filter::and),
                "OR" => self.each(meta, value)?.map(filter::or),
                "NOT" => self.conditions(meta, value)?.map(filter::not),
                name => {
                    let column = self.column(meta, name)?;
                    let value = crate::engine::async_graphql::Value::from_json(value.clone())
                        .map_err(|e| Error::new(e.to_string()))?;
                    column_filter(meta, &column.path(self.model), column, &value)
                        .map_err(|e| Error::new(format!("a rule of \"{}\": {}", self.table, e.message())))?
                }
            };

            let nothing = || Error::new(format!("a rule of \"{}\" has an empty condition \"{name}\"", self.table));
            all.push(condition.ok_or_else(nothing)?);
        }

        Ok((!all.is_empty()).then(|| filter::and(all)))
    }

    fn each(&self, meta: &Meta, conditions: &Json) -> Result<Option<Vec<Expr>>, Error> {
        let Json::Array(all) = conditions else {
            return Err(Error::new(format!("a rule of \"{}\" needs a list for AND and OR", self.table)));
        };

        // an empty list would grant every row with AND
        if all.is_empty() {
            return Ok(None);
        }

        all.iter().map(|one| self.conditions(meta, one)).collect()
    }
}
