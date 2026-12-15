//! Turning Toasty result records into JSON.

use serde_json::{Map, Number, Value as Json};
use toasty_core::schema::app::{FieldTy, ModelId, Schema};
use toasty_core::stmt::Value;

use crate::Error;

pub(crate) fn row(
    schema: &Schema,
    model: ModelId,
    value: Value,
    included: &[usize],
) -> Result<Json, Error> {
    let Value::Record(record) = value else {
        return Err(Error::new(format!("expected a record, got {value:?}")));
    };
    let fields = schema.model(model).fields();
    let mut out = Map::new();
    for (index, (field, value)) in fields.iter().zip(record.fields.into_iter()).enumerate() {
        let name = field.name.app.clone().unwrap_or_else(|| index.to_string());
        // A loaded deferred field arrives wrapped in a one-field record.
        let value = match value {
            Value::Record(mut r) if field.deferred && r.fields.len() == 1 => r.fields.remove(0),
            v => v,
        };
        match &field.ty {
            FieldTy::Primitive(_) => {
                out.insert(name, scalar(value)?);
            }
            FieldTy::BelongsTo(bt) if included.contains(&index) => {
                let v = match value {
                    Value::Null => Json::Null,
                    v => row(schema, bt.target, v, &[])?,
                };
                out.insert(name, v);
            }
            FieldTy::Has(has) if included.contains(&index) => {
                let Value::List(items) = value else {
                    return Err(Error::new(format!(
                        "expected a list for `{name}`, got {value:?}"
                    )));
                };
                let items = items
                    .into_iter()
                    .map(|v| row(schema, has.target, v, &[]))
                    .collect::<Result<Vec<_>, _>>()?;
                out.insert(name, Json::Array(items));
            }
            _ => {}
        }
    }
    Ok(Json::Object(out))
}

fn scalar(value: Value) -> Result<Json, Error> {
    Ok(match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(b),
        Value::I32(n) => Json::Number(n.into()),
        Value::I64(n) => Json::Number(n.into()),
        Value::F64(n) => Number::from_f64(n).map(Json::Number).unwrap_or(Json::Null),
        Value::String(s) => Json::String(s),
        other => return Err(Error::new(format!("unsupported value {other:?}"))),
    })
}
