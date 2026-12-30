//! What a read or write gets from JS.

use js_sys::Function;
use rumble::engine::Error;
use rumble::engine::loader::{Assignments, ListArgs};
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Direction, Expr};
use wasm_bindgen::prelude::*;

use super::{Session, model_id};
use crate::columns::Column;
use crate::errors::{rumble_err, setup_error};
use crate::filters::{FieldPath, Filter};
use crate::js::{self, Js};
use crate::options::known::check_names;

/// The options of a read or write: `{ where, orderBy, limit, offset, action }`.
pub(super) struct Options {
    pub model: ModelId,
    pub filter: Option<Expr>,
    pub order: Vec<(Expr, Direction)>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub action: String,
}

const OF_READS: [&str; 5] = ["where", "orderBy", "limit", "offset", "action"];
const OF_INSERTS: [&str; 1] = ["action"];
const OF_WRITES: [&str; 4] = ["where", "set", "returning", "action"];

/// The options of an update.
pub(super) struct UpdateOptions {
    pub model: ModelId,
    pub action: String,
    pub rows: ListArgs,
    pub set: Assignments,

    /// What the app fills in.
    pub defaults: Assignments,
}

impl Options {
    /// The rows a read goes to.
    pub fn rows(&self) -> ListArgs {
        let Self { filter, order, limit, offset, .. } = self;
        ListArgs { filter: filter.clone(), order: order.clone(), limit: *limit, offset: *offset }
    }

    /// The rows a write goes to. `where` is required, so a forgotten one can't
    /// change every row; `Filter.always()` opts into that.
    pub fn written(&self, table: &str, write: &str) -> Result<ListArgs, JsValue> {
        if self.filter.is_none() {
            return Err(rumble_err(Error::bad_request(format!(
                "{write} on `{table}` needs `where` (`where: Filter.always()` for every row the caller may {write})"
            ))));
        }

        Ok(self.rows())
    }
}

impl Session {
    pub(super) fn read_options(&self, table: &str, options: &JsValue) -> Result<Options, JsValue> {
        check_names(options, &format!("a read of `{table}`"), &OF_READS)?;
        self.options(table, options, "read", self.shared.read_filter(table, js::get(options, "where")?)?)
    }

    pub(super) fn insert_options(&self, table: &str, options: &JsValue) -> Result<Options, JsValue> {
        check_names(options, &format!("an insert into `{table}`"), &OF_INSERTS)?;
        self.options(table, options, "create", None)
    }

    /// The options of an update or a delete.
    pub(super) fn write_options(&self, table: &str, options: &JsValue, action: &str) -> Result<Options, JsValue> {
        let known = OF_WRITES.into_iter().filter(|name| *name != "set" || action == "update");
        check_names(options, &format!("{action} on `{table}`"), &known.collect::<Vec<_>>())?;
        self.options(table, options, action, self.shared.read_written(table, js::get(options, "where")?)?)
    }

    pub(super) fn update_options(&self, table: &str, options: &JsValue) -> Result<UpdateOptions, JsValue> {
        let set = js::get(options, "set")?;
        let options = self.write_options(table, options, "update")?;
        let model = options.model;
        let set = if set.is_null_or_undefined() {
            vec![]
        } else {
            self.shared.tables.columns.assignments(model, table, &set)?
        };

        let rows = options.written(table, "update")?;
        let defaults = self.defaults(model, |c| c.on_update.as_ref(), &set)?;
        Ok(UpdateOptions { model, action: options.action, rows, set, defaults })
    }

    fn options(
        &self,
        table: &str,
        options: &JsValue,
        action: &str,
        filter: Option<Filter>,
    ) -> Result<Options, JsValue> {
        let number = |name| {
            let value = js::get(options, name)?;
            if value.is_null_or_undefined() {
                return Ok(None);
            }

            let number = value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64);
            number.map(Some).ok_or_else(|| {
                setup_error(format!("`{name}` on \"{table}\" is a number, got {}", js::json_text(&value)))
            })
        };

        Ok(Options {
            model: model_id(&self.session, table)?,
            filter: filter.map(|f| f.expr),
            order: self.order(table, &js::get(options, "orderBy")?)?,
            limit: number("limit")?,
            offset: number("offset")?,
            action: js::text(options, "action")?.unwrap_or_else(|| action.into()),
        })
    }

    /// The sort keys of an `orderBy`, first one first.
    fn order(&self, table: &str, order_by: &JsValue) -> Result<Vec<(Expr, Direction)>, JsValue> {
        let given = js::entries(order_by).into_iter().filter(|(_, direction)| !direction.is_undefined());
        given.map(|(name, direction)| self.sort_key(table, &name, &direction)).collect()
    }

    fn sort_key(&self, table: &str, name: &str, direction: &JsValue) -> Result<(Expr, Direction), JsValue> {
        let column = FieldPath::resolve(self.shared.tables.schema(self.session.meta()), table, &[name])?
            .filter(FieldPath::is_column);
        let column = column.ok_or_else(|| setup_error(format!("`orderBy`: \"{table}\" has no column `{name}`")))?;
        let direction = match direction.as_string().as_deref() {
            Some("asc") => Direction::Asc,
            Some("desc") => Direction::Desc,
            _ => {
                let given = js::json_text(direction);
                return Err(setup_error(format!("`orderBy` sorts `{name}` by \"asc\" or \"desc\", got {given}")));
            }
        };

        Ok((column.path(), direction))
    }

    /// What the app fills in for the columns `row` leaves out. The caller needs
    /// no right to set them.
    pub(super) fn defaults(
        &self,
        model: ModelId,
        on_write: impl Fn(&Column) -> Option<&Js<Function>>,
        row: &Assignments,
    ) -> Result<Assignments, JsValue> {
        let mut out = vec![];

        for column in self.shared.tables.columns.of(model) {
            let given = || row.iter().any(|(index, _)| *index == column.meta.index);
            let Some(make) = on_write(column).filter(|_| !given()) else { continue };
            let value = make.call0(&JsValue::UNDEFINED)?;

            // Drizzle's SQL
            if js::get(&value, "getSQL")?.is_function() {
                return Err(setup_error(format!(
                    "the default of \"{}\" is SQL, which `guarded` can't write: return a value",
                    column.meta.name
                )));
            }

            if !value.is_undefined() {
                out.push((column.meta.index, Expr::Value(column.value(&value)?)));
            }
        }

        Ok(out)
    }
}
