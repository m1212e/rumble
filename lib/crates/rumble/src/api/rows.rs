//! Rows of the engine as instances of your models, and back to their keys.

use std::borrow::Borrow;

use crate::engine::graphql::camel_case;
use crate::engine::loader::Row;
use crate::engine::value;
use toasty::schema::Model;
use toasty::stmt::IntoExpr;
use toasty_core::stmt::{Expr, Value, ValueRecord};

use crate::{Error, Json, JsonMap, Meta};

/// A row as the typed model `M`. Columns the caller may not see are `None`;
/// a hidden column of a field that can't be `None` fails the row.
pub(crate) fn load_row<M: Model>(meta: &Meta, row: &Row) -> Result<M, Error> {
    let m = meta.model(row.model);
    let mut values = row.values.clone();
    if row.hidden.is_some() {
        for c in &m.columns {
            if !row.is_hidden(c.index) {
                continue;
            }

            if !c.nullable {
                return Err(Error::forbidden(format!(
                    "Not allowed to read `{}` of this `{}` (make the field an `Option` to read the row without it)",
                    c.name, m.name
                )));
            }

            values[c.index] = Value::Null;
        }
    }

    // Toasty loads these on demand only, and takes no value for them here
    for field in M::schema().fields().iter().filter(|field| field.deferred) {
        values[field.id.index] = Value::Null;
    }

    let record = Value::Record(ValueRecord::from_vec(values));

    <M as toasty::schema::Load>::load(record)
        .map_err(|e| Error::internal(format!("reading a `{}` row: {e}", std::any::type_name::<M>())))
}

pub(crate) fn load_rows<M: Model>(meta: &Meta, rows: &[impl Borrow<Row>]) -> Result<Vec<M>, Error> {
    rows.iter().map(|r| load_row::<M>(meta, r.borrow())).collect()
}

/// The primary key values of a model instance.
pub(crate) fn key_of<M: IntoExpr<M>>(model: &M) -> Result<Vec<Value>, Error> {
    let expr: Expr = model.by_ref().into();
    match expr {
        Expr::Value(Value::Record(r)) => Ok(r.fields.into_iter().collect()),
        Expr::Record(r) => r.fields.into_iter().map(key_value).collect(),
        single => Ok(vec![key_value(single)?]),
    }
}

/// The value of one column of a key; newtypes are records.
fn key_value(expr: Expr) -> Result<Value, Error> {
    match expr {
        Expr::Value(value) => Ok(value),
        Expr::Record(r) => {
            Ok(Value::Record(ValueRecord::from_vec(r.fields.into_iter().map(key_value).collect::<Result<_, _>>()?)))
        }
        other => Err(Error::internal(format!("can't read a primary key from {other:?}"))),
    }
}

/// The primary key as JSON, the way custom fields hand rows to the engine.
pub(crate) fn key_json<M: Model + IntoExpr<M>>(model: &M) -> Result<Json, Error> {
    let key = key_of(model)?;
    if let [single] = key.as_slice() {
        return Ok(value::key_to_json(single));
    }

    let schema = M::schema();
    let root = schema.as_root_unwrap();
    let mut out = JsonMap::new();
    for (field, value) in root.primary_key_fields().zip(&key) {
        out.insert(camel_case(field.name.app.as_deref().unwrap_or_default()), value::key_to_json(value));
    }

    Ok(Json::Object(out))
}
