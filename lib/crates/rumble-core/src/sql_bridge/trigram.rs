//! pg_trgm search (`%` and `<->`). Each piece is planned as a marker, a `LIKE`
//! whose pattern starts with one of [`MARKERS`], so Toasty plans the query as
//! usual; [`rewrite`] then puts the real expression into the serialized SQL.
//! Delete a marker once Toasty supports the expression.

use std::sync::LazyLock;

use toasty_core::driver::operation::TypedValue;
use toasty_core::stmt::{Expr, Path, Value};

/// What the parameters of markers start with.
struct Markers {
    matches: String,
    distance: String,
}

/// Random per process, so no value a client sends reads as a marker.
static MARKERS: LazyLock<Markers> = LazyLock::new(|| {
    let secret = crate::random_id();
    Markers { matches: format!("\u{1}{secret}-match:"), distance: format!("\u{1}{secret}-distance:") }
});

/// The term of a [`trigram_match`] pattern, `None` for any other text.
pub(crate) fn match_term(pattern: &str) -> Option<&str> {
    pattern.strip_prefix(&MARKERS.matches)
}

/// The term of a [`trigram_distance`] prefix, `None` for any other text.
pub(crate) fn distance_term(prefix: &str) -> Option<&str> {
    prefix.strip_prefix(&MARKERS.distance)
}

/// `column % term`: the column is similar to the term.
pub fn trigram_match(column: Path, term: &str) -> Expr {
    Expr::like(column.into_stmt(), Value::String(format!("{}{term}", MARKERS.matches)))
}

/// The summed trigram distance of the columns to the term, per column
/// `COALESCE(column::text <-> term, 1)`: 0 for the same text, 1 for nothing
/// in common. Planned as an OR of markers (Toasty cannot lower `+` there yet).
pub fn trigram_distance(columns: Vec<Path>, term: &str) -> Option<Expr> {
    let mut markers: Vec<Expr> = columns
        .into_iter()
        // not a LIKE: Toasty 0.12 panics on LIKE in ORDER BY
        .map(|c| Expr::starts_with(c.into_stmt(), Value::String(format!("{}{term}", MARKERS.distance))))
        .collect();

    match markers.len() {
        0 => None,
        1 => markers.pop(),
        _ => Some(Expr::or_from_vec(markers)),
    }
}

pub(super) fn has_marker(params: &[TypedValue]) -> bool {
    params.iter().any(|p| matches!(&p.value, Value::String(s) if match_term(s).or(distance_term(s)).is_some()))
}

/// Replaces the markers in serialized SQL with the real expressions and
/// their parameters with the plain terms.
pub fn rewrite(sql: &str, params: &mut [TypedValue]) -> String {
    let mut sql = sql.to_string();
    for (i, p) in params.iter_mut().enumerate() {
        let Value::String(s) = &p.value else { continue };
        let (template, op, term) = if let Some(t) = match_term(s) {
            ("{c} % {p}", "LIKE", t)
        } else if let Some(t) = distance_term(s) {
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

#[cfg(test)]
mod tests {
    use toasty_core::schema::db::Type;

    use super::*;

    fn text(s: &str) -> TypedValue {
        TypedValue { value: Value::String(s.into()), ty: Type::Text }
    }

    #[test]
    fn rewrites_markers() {
        let mut params =
            vec![text("x"), text(&format!("{}gods", MARKERS.matches)), text(&format!("{}gods", MARKERS.distance))];
        let sql = r#"SELECT 1 FROM t WHERE (tbl_0_1."title" LIKE $2 AND "a"."b" = $1) ORDER BY (tbl_0_1."title" ^@ $3 OR tbl_0_1."blurb" ^@ $3) ASC"#;
        let out = rewrite(sql, &mut params);
        assert_eq!(
            out,
            r#"SELECT 1 FROM t WHERE (tbl_0_1."title" % $2 AND "a"."b" = $1) ORDER BY (COALESCE(tbl_0_1."title"::text <-> $3, 1) + COALESCE(tbl_0_1."blurb"::text <-> $3, 1)) ASC"#
        );

        assert!(matches!(&params[1].value, Value::String(s) if s == "gods"));
    }
}
