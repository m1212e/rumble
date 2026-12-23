//! A temporary bridge for SQL that Toasty cannot express yet: pg_trgm search
//! (`%` and `<->`). Each piece is planned as a marker, a `LIKE` whose
//! pattern starts with [`MARK`], so Toasty plans the query as usual. The
//! [`Bridge`] driver then rewrites the serialized SQL. Delete a marker once
//! Toasty supports the expression.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use toasty_core::driver::operation::{RawSql, RawSqlRet, TypedValue};
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse, Operation};
use toasty_core::schema::Schema;
use toasty_core::schema::db::{AppliedMigration, Type};
use toasty_core::stmt::{Expr, Path, Value};

const MARK: char = '\u{1}';
pub(crate) const MATCH: &str = "\u{1}trgm-match:";
pub(crate) const DISTANCE: &str = "\u{1}trgm-distance:";

/// `column % term`: the column is similar to the term.
pub fn trigram_match(column: Path, term: &str) -> Expr {
    Expr::like(column.into_stmt(), Value::String(format!("{MATCH}{term}")))
}

/// The summed trigram distance of the columns to the term, per column
/// `COALESCE(column::text <-> term, 1)`: 0 for the same text, 1 for nothing
/// in common. Planned as an OR of markers (Toasty cannot lower `+` there yet).
pub fn trigram_distance(columns: Vec<Path>, term: &str) -> Option<Expr> {
    let mut markers: Vec<Expr> = columns
        .into_iter()
        // not a LIKE: Toasty 0.12 panics on LIKE in ORDER BY
        .map(|c| Expr::starts_with(c.into_stmt(), Value::String(format!("{DISTANCE}{term}"))))
        .collect();

    match markers.len() {
        0 => None,
        1 => markers.pop(),
        _ => Some(Expr::or_from_vec(markers)),
    }
}

/// The Postgres enum (or enum array) a parameter is stored as. Catalogs quote
/// the names of enums, and only those.
fn enum_type(p: &TypedValue) -> Option<String> {
    match &p.ty {
        Type::Custom(name) if name.starts_with('"') => {
            // Toasty types a list compared with an array column by its element
            let list = if matches!(p.value, Value::List(_)) { "[]" } else { "" };
            Some(format!("{name}{list}"))
        }
        Type::List(inner) => match inner.as_ref() {
            Type::Custom(name) if name.starts_with('"') => Some(format!("{name}[]")),
            _ => None,
        },
        _ => None,
    }
}

/// Sends enum values as text and casts them in SQL: drivers don't know the
/// database's enum types, and Toasty's Postgres driver panics on them.
fn cast_enums(sql: &str, params: &mut [TypedValue]) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut quote = None;
    let mut chars = sql.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        out.push(c);

        match quote {
            Some(q) if q == c => quote = None,
            None if matches!(c, '\'' | '"') => quote = Some(c),
            _ => {}
        }

        if c != '$' || quote.is_some() {
            continue;
        }

        let digits = sql[i + 1..].chars().take_while(char::is_ascii_digit).count();
        let number = &sql[i + 1..i + 1 + digits];
        out.push_str(number);
        chars.by_ref().take(digits).for_each(drop);

        let param = number.parse::<usize>().ok().and_then(|n| params.get(n.checked_sub(1)?));
        if let Some(name) = param.and_then(enum_type) {
            let text = if name.ends_with("[]") { "text[]" } else { "text" };
            out.push_str(&format!("::{text}::{name}"));
        }
    }

    for p in params.iter_mut() {
        if let Some(name) = enum_type(p) {
            p.ty = if name.ends_with("[]") { Type::List(Box::new(Type::Text)) } else { Type::Text };
        }
    }

    out
}

fn has_marker(params: &[TypedValue]) -> bool {
    params.iter().any(|p| matches!(&p.value, Value::String(s) if s.starts_with(MARK)))
}

/// Replaces the markers in serialized SQL with the real expressions and
/// their parameters with the plain terms.
pub fn rewrite(sql: &str, params: &mut [TypedValue]) -> String {
    let mut sql = sql.to_string();
    for (i, p) in params.iter_mut().enumerate() {
        let Value::String(s) = &p.value else { continue };
        let (template, op, term) = if let Some(t) = s.strip_prefix(MATCH) {
            ("{c} % {p}", "LIKE", t)
        } else if let Some(t) = s.strip_prefix(DISTANCE) {
            ("COALESCE({c}::text <-> {p}, 1)\u{2}", "^@", t)
        } else {
            continue;
        };

        let term = term.to_string();
        let param = format!("${}", i + 1);
        let needle = format!(" {op} {param}");
        let mut from = 0;
        while let Some(found) = sql[from..].find(&needle).map(|f| f + from) {
            let end = found + needle.len();
            // `$1` must not match `$12`
            if sql[end..].starts_with(|c: char| c.is_ascii_digit()) {
                from = end;
                continue;
            }

            let start = operand_start(&sql, found);
            let column = sql[start..found].to_string();
            let replacement = template.replace("{c}", &column).replace("{p}", &param);
            sql.replace_range(start..end, &replacement);
            from = start + replacement.len();
        }

        p.value = Value::String(term);
    }

    // the OR between distance markers is a sum
    sql.replace("\u{2} OR ", " + ").replace('\u{2}', "")
}

/// The start of the column reference that ends at `end`, e.g. `tbl_0_1."title"`.
fn operand_start(sql: &str, end: usize) -> usize {
    let bytes = sql.as_bytes();
    let mut i = end;
    let mut quoted = false;
    while i > 0 {
        let c = bytes[i - 1];
        if c == b'"' {
            quoted = !quoted;
        } else if !quoted && matches!(c, b' ' | b'(' | b',') {
            break;
        }

        i -= 1;
    }

    i
}

/// The table name Toasty quotes as `"schema"."table"`: Toasty has no
/// schemas yet and writes names between quotes as they are. Delete once it
/// knows schemas.
pub fn table_name(schema: Option<&str>, table: &str) -> String {
    match schema {
        Some(schema) => format!("{schema}\".\"{table}"),
        None => table.to_string(),
    }
}

/// The schema and table of a name from [`table_name`].
pub fn split_table_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once("\".\"") {
        Some((schema, table)) => (Some(schema), table),
        None => (None, name),
    }
}

/// Wraps a driver to rewrite the markers of this module.
#[derive(Debug)]
pub struct Bridge<D>(pub D);

#[async_trait]
impl<D: Driver> Driver for Bridge<D> {
    fn url(&self) -> Cow<'_, str> {
        self.0.url()
    }

    fn capability(&self) -> &'static Capability {
        self.0.capability()
    }

    async fn connect(&self, cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        Ok(Box::new(BridgeConnection(self.0.connect(cx).await?)))
    }

    fn max_connections(&self) -> Option<usize> {
        self.0.max_connections()
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        self.0.reset_db().await
    }
}

/// The `db.query` span of one statement (OpenTelemetry's database client
/// conventions), named after its operation, e.g. `SELECT`.
fn query_span(schema: &Schema, op: &Operation) -> tracing::Span {
    use tracing::field::Empty;

    let span = crate::telemetry::span!(
        "db.query",
        otel.name = Empty,
        otel.kind = "client",
        db.system.name = "postgresql",
        db.operation.name = Empty,
        db.query.text = Empty,
    );

    if span.is_disabled() {
        return span;
    }

    let text = match op {
        Operation::QuerySql(q) => {
            let statement = toasty_sql::Statement::from(q.stmt.clone());
            toasty_sql::Serializer::postgresql(&schema.db).serialize(&statement)
        }
        Operation::RawSql(q) => q.sql.clone(),
        op => {
            span.record("otel.name", op.name());
            span.record("db.operation.name", op.name());
            return span;
        }
    };

    let operation = text.split_whitespace().next().unwrap_or("").to_uppercase();
    span.record("otel.name", operation.as_str());
    span.record("db.operation.name", operation.as_str());
    span.record("db.query.text", text.as_str());
    span
}

#[derive(Debug)]
struct BridgeConnection(Box<dyn Connection>);

#[async_trait]
impl Connection for BridgeConnection {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        let op = match op {
            Operation::QuerySql(q) if has_marker(&q.params) || q.params.iter().any(|p| enum_type(p).is_some()) => {
                let statement = toasty_sql::Statement::from(q.stmt);
                let text = toasty_sql::Serializer::postgresql(&schema.db).serialize(&statement);
                let mut params = q.params;
                let sql = cast_enums(&rewrite(&text, &mut params), &mut params);
                let ret = match q.ret {
                    Some(types) => RawSqlRet::Types(types),
                    None => RawSqlRet::None,
                };

                Operation::RawSql(RawSql { sql, params, ret })
            }
            Operation::RawSql(mut q) if q.params.iter().any(|p| enum_type(p).is_some()) => {
                q.sql = cast_enums(&q.sql, &mut q.params);
                Operation::RawSql(q)
            }
            op => op,
        };

        let span = query_span(schema, &op);
        let result = tracing::Instrument::instrument(self.0.exec(schema, op), span.clone()).await;
        if let Err(e) = &result {
            crate::telemetry::fail(&span, &e.to_string());
        }

        result
    }

    fn is_valid(&self) -> bool {
        self.0.is_valid()
    }

    async fn ping(&mut self) -> toasty_core::Result<()> {
        self.0.ping().await
    }

    async fn push_schema(&mut self, schema: &Schema) -> toasty_core::Result<()> {
        self.0.push_schema(schema).await
    }

    async fn applied_migrations(&mut self) -> toasty_core::Result<Vec<AppliedMigration>> {
        self.0.applied_migrations().await
    }

    async fn apply_migration(
        &mut self,
        id: u64,
        name: &str,
        migration: &toasty_core::schema::db::Migration,
    ) -> toasty_core::Result<()> {
        self.0.apply_migration(id, name, migration).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> TypedValue {
        TypedValue { value: Value::String(s.into()), ty: Type::Text }
    }

    #[test]
    fn rewrites_markers() {
        let mut params = vec![text("x"), text(&format!("{MATCH}gods")), text(&format!("{DISTANCE}gods"))];
        let sql = r#"SELECT 1 FROM t WHERE (tbl_0_1."title" LIKE $2 AND "a"."b" = $1) ORDER BY (tbl_0_1."title" ^@ $3 OR tbl_0_1."blurb" ^@ $3) ASC"#;
        let out = rewrite(sql, &mut params);
        assert_eq!(
            out,
            r#"SELECT 1 FROM t WHERE (tbl_0_1."title" % $2 AND "a"."b" = $1) ORDER BY (COALESCE(tbl_0_1."title"::text <-> $3, 1) + COALESCE(tbl_0_1."blurb"::text <-> $3, 1)) ASC"#
        );

        assert!(matches!(&params[1].value, Value::String(s) if s == "gods"));
    }
}
