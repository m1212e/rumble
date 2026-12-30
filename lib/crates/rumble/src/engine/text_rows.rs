//! Statements whose rows are one text each.

use toasty::stmt::Value;
use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::db;
use toasty_core::stmt::Type;

use crate::engine::Error;

/// The text of the only row.
pub(crate) fn only(mut texts: Vec<String>) -> Result<String, Error> {
    texts.pop().ok_or_else(|| Error::new("unexpected plan result"))
}

/// Runs a statement returning one row with one text column, for the text `$1`.
pub(crate) async fn one_for(db: &mut dyn toasty::Executor, sql: &str, param: &str) -> Result<String, Error> {
    let param = TypedValue { value: Value::String(param.to_owned()), ty: db::Type::Text };
    only(texts(db, sql, vec![param]).await?)
}

/// Runs a statement whose rows are one text column each.
pub(crate) async fn texts(
    db: &mut dyn toasty::Executor,
    sql: impl Into<String>,
    params: Vec<TypedValue>,
) -> Result<Vec<String>, Error> {
    let mut query = toasty::sql::query(sql).column_types([Type::String]);
    for p in params {
        query = query.bind_typed(p.value, p.ty);
    }

    let rows = query.exec(db).await.map_err(Error::from)?;
    let rows = rows.into_iter().map(|row| text(row).ok_or_else(|| Error::new("unexpected result of a statement")));
    rows.collect()
}

fn text(row: Value) -> Option<String> {
    match row {
        Value::Record(r) => match r.fields.into_iter().next() {
            Some(Value::String(s)) => Some(s),
            _ => None,
        },
        _ => None,
    }
}
