//! Finding the parameters in the SQL Toasty wrote.

use std::ops::Range;

use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::db;
use toasty_core::stmt::Value;

/// Stands for the table in SQL that the host puts its own table into.
pub(crate) const TABLE_MARKER: &str = "__rumble_table__";

/// A place in SQL where something else goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Hole {
    /// `$n`, the index of the parameter: `$1` is 0.
    Param(usize),

    /// [`TABLE_MARKER`]
    Table,
}

/// The holes of `sql` and where they are. Names and strings may contain what
/// looks like one, so what is in quotes is skipped.
fn holes(sql: &str) -> impl Iterator<Item = (Range<usize>, Hole)> {
    let bytes = sql.as_bytes();
    let (mut at, mut quote) = (0, None);

    std::iter::from_fn(move || {
        while let Some(&byte) = bytes.get(at) {
            let start = at;
            at += 1;

            match (quote, byte) {
                // a doubled quote ends one string and starts the next
                (Some(open), _) if open == byte => quote = None,
                (Some(_), _) => {}
                (None, b'"' | b'\'') => quote = Some(byte),
                (None, b'$') => {
                    at += bytes[at..].iter().take_while(|b| b.is_ascii_digit()).count();
                    let number = sql[start + 1..at].parse::<usize>().ok();

                    if let Some(index) = number.and_then(|n| n.checked_sub(1)) {
                        return Some((start..at, Hole::Param(index)));
                    }
                }
                (None, b'_') if bytes[start..].starts_with(TABLE_MARKER.as_bytes()) => {
                    at = start + TABLE_MARKER.len();
                    return Some((start..at, Hole::Table));
                }
                _ => {}
            }
        }

        None
    })
}

/// Writes the type of each parameter behind it: `$1` as `$1::int8`. JS clients
/// send parameters untyped (unlike tokio-postgres, which prepares with
/// explicit OIDs), and Postgres would otherwise guess `text` for them inside
/// `VALUES` lists.
pub(crate) fn cast_params(sql: &str, params: &[TypedValue]) -> String {
    let mut out = String::with_capacity(sql.len() + params.len() * 8);
    let mut copied = 0;

    for (range, hole) in holes(sql) {
        let Hole::Param(index) = hole else { continue };
        let Some((param, cast)) = params.get(index).and_then(|param| Some((param, pg_cast(&param.ty)?))) else {
            continue;
        };

        // Toasty types a list compared with an array column by its element
        let list = if matches!(param.value, Value::List(_)) && !cast.ends_with("[]") { "[]" } else { "" };
        out.push_str(&sql[copied..range.end]);
        if is_enum(&param.ty) {
            // clients don't know the enums of the database: sent as text
            out.push_str(if cast.ends_with("[]") || !list.is_empty() { "::text[]" } else { "::text" });
        }

        out.push_str(&format!("::{cast}{list}"));
        copied = range.end;
    }

    out.push_str(&sql[copied..]);
    out
}

/// Whether values of the type are those of a Postgres enum, or lists of them.
/// The catalog quotes the names of enums, and only those.
fn is_enum(ty: &db::Type) -> bool {
    match ty {
        db::Type::List(item) => is_enum(item),
        db::Type::Custom(name) => name.starts_with('"'),
        _ => false,
    }
}

/// Postgres' name for the type of a parameter, unless Postgres should find it
/// out by itself.
fn pg_cast(ty: &db::Type) -> Option<String> {
    let name = match ty {
        db::Type::List(item) => return pg_cast(item).map(|item| format!("{item}[]")),
        db::Type::Boolean => "bool",
        db::Type::Integer(2) => "int2",
        db::Type::Integer(4) => "int4",
        db::Type::Integer(8) => "int8",
        db::Type::Float(4) => "float4",
        db::Type::Float(8) => "float8",
        // untyped, so Postgres reads them as whatever the other side is
        // (an enum array compared with a list of strings, a uuid...)
        db::Type::Text | db::Type::VarChar(_) => return None,
        db::Type::Uuid => "uuid",
        db::Type::Numeric(_) => "numeric",
        db::Type::Document { binary: true } | db::Type::Jsonb => "jsonb",
        db::Type::Document { binary: false } | db::Type::Json => "json",
        // a cast to `bit` alone means `bit(1)`
        db::Type::Custom(name) if name == "bit" => return None,
        db::Type::Custom(name) => name,
        _ => return None,
    };

    Some(name.to_string())
}

/// Cuts `sql` at its holes: the text around them, and what goes into each.
pub(crate) fn template(sql: &str) -> (Vec<&str>, Vec<Hole>) {
    let (mut strings, mut cuts) = (vec![], vec![]);
    let mut start = 0;

    for (range, hole) in holes(sql) {
        strings.push(&sql[start..range.start]);
        cuts.push(hole);
        start = range.end;
    }

    strings.push(&sql[start..]);
    (strings, cuts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(ty: db::Type, value: Value) -> TypedValue {
        TypedValue { ty, value }
    }

    #[test]
    fn parameters_get_their_types() {
        let params = [
            typed(db::Type::Integer(4), Value::I32(1)),
            typed(db::Type::Text, Value::String("a".into())),
            typed(db::Type::Integer(8), Value::List(vec![])),
            typed(db::Type::List(Box::new(db::Type::Uuid)), Value::List(vec![])),
        ];

        assert_eq!(
            cast_params("a = $1 AND b = $2 AND c = ANY($3) AND d = ANY($4) AND $9", &params),
            "a = $1::int4 AND b = $2 AND c = ANY($3::int8[]) AND d = ANY($4::uuid[]) AND $9"
        );
    }

    #[test]
    fn enums_are_sent_as_text() {
        let mood = || db::Type::Custom(r#""app"."mood""#.into());
        let params = [
            typed(mood(), Value::String("sad".into())),
            typed(mood(), Value::List(vec![])),
            typed(db::Type::List(Box::new(mood())), Value::List(vec![])),
        ];

        assert_eq!(
            cast_params("a = $1 AND b @> $2 AND c = $3", &params),
            r#"a = $1::text::"app"."mood" AND b @> $2::text[]::"app"."mood"[] AND c = $3::text[]::"app"."mood"[]"#
        );
    }

    #[test]
    fn names_and_strings_are_left_alone() {
        let params = [typed(db::Type::Integer(4), Value::I32(1))];

        for (sql, cast) in [
            (r#""price$1" = $1"#, r#""price$1" = $1::int4"#),
            (r#""it's" = $1"#, r#""it's" = $1::int4"#),
            (r#"'say "$1"' || $1"#, r#"'say "$1"' || $1::int4"#),
            ("'it''s $1' || $1", "'it''s $1' || $1::int4"),
            ("'ö' || $1 || 'ö$'", "'ö' || $1::int4 || 'ö$'"),
        ] {
            assert_eq!(cast_params(sql, &params), cast);
        }
    }

    #[test]
    fn sql_is_cut_at_parameters_and_tables() {
        assert_eq!(
            template(r#"(__rumble_table__."a" = $1::int4 AND $12)"#),
            (vec!["(", r#"."a" = "#, "::int4 AND ", ")"], vec![Hole::Table, Hole::Param(0), Hole::Param(11)])
        );

        assert_eq!(template("(FALSE)"), (vec!["(FALSE)"], vec![]));

        assert_eq!(
            template(r#"__rumble_table__."it's $1" = 'say "$2" ö' || $3"#),
            (vec!["", r#"."it's $1" = 'say "$2" ö' || "#, ""], vec![Hole::Table, Hole::Param(2)])
        );
    }
}
