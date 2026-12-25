//! Values of Postgres enums, which drivers don't know the types of.

use toasty_core::driver::operation::TypedValue;
use toasty_core::schema::db::Type;
use toasty_core::stmt::Value;

pub(super) fn has_enum(params: &[TypedValue]) -> bool {
    params.iter().any(|p| enum_type(p).is_some())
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
pub(super) fn cast_enums(sql: &str, params: &mut [TypedValue]) -> String {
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
